#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod output;
mod rec;
mod sink;
mod update;
mod util;

use windows_capture::monitor::Monitor;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, SetFocus, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, ShellExecuteW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLS_OVERLAY: PCWSTR = w!("SaicordOverlay");
const CLS_BAR: PCWSTR = w!("SaicordBar");
const CLS_CHIP: PCWSTR = w!("SaicordChip");
const CLS_FRAME: PCWSTR = w!("SaicordFrame");
const CLS_TOAST: PCWSTR = w!("SaicordToast");
const CLS_TRAY: PCWSTR = w!("SaicordTray");

const WM_APP_START: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const WM_APP_UPDATE: u32 = WM_APP + 3;
const WM_APP_UPGRADE_DONE: u32 = WM_APP + 4;
const WM_APP_CHECK_DONE: u32 = WM_APP + 5;
static CHECK_MESSAGE: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

// 窗口的创建和销毁只留给主消息线程；任务启动前保存目标句柄。
fn post_ui(tray: usize, msg: u32, code: usize) {
    unsafe {
        let _ = PostMessageW(Some(HWND(tray as *mut _)), msg, WPARAM(code), LPARAM(0));
    }
}

static TRAY_ONLY: AtomicBool = AtomicBool::new(false);
/// 有新版本时:(tag, 下载地址)
static UPDATE_READY: parking_lot::Mutex<Option<(String, String)>> = parking_lot::Mutex::new(None);
/// 升级失败的说明
static UPDATE_ERR: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

const HOTKEY_START: i32 = 1;
const HOTKEY_STOP: i32 = 2;

const MENU_START: usize = 1;
const MENU_STOP: usize = 2;
const MENU_CONFIG: usize = 3;
const MENU_QUIT: usize = 4;
const MENU_FPS: usize = 5;
const MENU_UPGRADE: usize = 6;
const MENU_CHECK: usize = 7;

/// 未选中区域：半透明黑（0xAARRGGBB）
const DIM: u32 = 0x6600_0000;
/// 选区边框 / 录制框：琥珀 #FF9A4D
const ACCENT: u32 = 0xFF_FF_9A_4D;

const fn rgb(r: u32, g: u32, b: u32) -> COLORREF {
    COLORREF(r | (g << 8) | (b << 16))
}
const C_BG: COLORREF = rgb(0x1C, 0x1C, 0x1E);
const C_TEXT: COLORREF = rgb(0xFF, 0xFF, 0xFF);
const C_MUTED: COLORREF = rgb(0x9A, 0x9A, 0xA0);
const C_ACCENT: COLORREF = rgb(0xFF, 0x9A, 0x4D);
const C_HOVER: COLORREF = rgb(0x2E, 0x2E, 0x32);

struct Dib {
    hdc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    ptr: *mut u32,
    w: i32,
    h: i32,
}

struct App {
    hinst: HINSTANCE,
    tray: HWND,
    hicon: HICON,
    cfg: config::Config,
    overlay: HWND,
    bar: HWND,
    chip: HWND,
    toast: HWND,
    frames: Vec<HWND>,
    hfont: HFONT,
    hfont_bold: HFONT,
    scale: f32,
    mon: RECT,
    monitor: HMONITOR,
    sel: Option<RECT>,
    drag: Option<POINT>,
    dib: Option<Dib>,
    audio_on: bool,
    audio_dev: Option<audio::AudioInfo>,
    recording: bool,
    selecting: bool,
    started_at: Instant,
    output: Option<String>,
    ctl: Option<rec::Control>,
    audio_stop: Arc<AtomicBool>,
    audio_thread: Option<audio::Worker>,
    saving: Option<std::thread::JoinHandle<Result<String, String>>>,
    quit_after_save: bool,
    upgrading: bool,
    first_frame: Arc<AtomicBool>,
    frame_count: Arc<AtomicU64>,
    bar_hover: i32,
    timer_pending: bool,
    software: bool,
}

static mut APP: Option<App> = None;

#[allow(static_mut_refs)]
fn app() -> &'static mut App {
    unsafe { APP.as_mut().expect("app not initialised") }
}

fn s(v: i32) -> i32 {
    let a = app();
    (v as f32 * a.scale).round() as i32
}

fn bar_w() -> i32 {
    s(236)
}
fn bar_h() -> i32 {
    s(48)
}

pub fn log(msg: &str) {
    use std::io::Write;
    let path = match std::env::var("SAICORD_LOG") {
        Ok(p) if !p.is_empty() => std::path::PathBuf::from(p),
        _ => match std::env::var("LOCALAPPDATA") {
            Ok(dir) => {
                let dir = std::path::PathBuf::from(dir).join("saicord");
                let _ = std::fs::create_dir_all(&dir);
                dir.join("saicord.log")
            }
            Err(_) => return,
        },
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}


// ---------------------------------------------------------------- 测试模式
// 无窗口、无遮罩：`saicord.exe --test <mode> ...`，只写日志不弹任何界面。
//   encode  <w> <h> <fps> <secs> <out>            合成画面走同一个编码器
//   capture <x> <y> <w> <h> <secs> <out> [audio]  真实采集指定矩形（物理像素）
//   info                                          显示器物理尺寸
fn test_mode(args: &[String]) {
    use crate::sink::Encoder as VideoEncoder;
    let mode = args.first().map(|s| s.as_str()).unwrap_or("");
    match mode {
        "info" => unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN);
            let h = GetSystemMetrics(SM_CYSCREEN);
            log(&format!("info: screen {}x{}", w, h));
        },
        "encode" => {
            let w: u32 = args[1].parse().unwrap();
            let h: u32 = args[2].parse().unwrap();
            let fps: u32 = args[3].parse().unwrap();
            let secs: u32 = args[4].parse().unwrap();
            let out = args[5].clone();
            let value = |prefix: &str| args.iter().find_map(|s| s.strip_prefix(prefix)?.parse::<u64>().ok());
            let n = value("--ticks=").unwrap_or(u64::from(fps) * u64::from(secs));
            let samples = value("--samples=").unwrap_or(n).min(n);
            if n == 0 || n > 1_000_000_000 || samples == 0 || fps == 0 {
                log("合成测试时长、时隙或帧率无效");
                return;
            }
            let bitrate = if args.iter().any(|s| s == "--live-bitrate") {
                rec::bitrate(w, h, fps)
            } else if u64::from(w) * u64::from(h) > 1920 * 1080 {
                16_000_000
            } else {
                8_000_000
            };
            let tone = args.iter().any(|s| s == "tone");
            let work = output::work_path(&out);
            let mut enc = match VideoEncoder::new(w, h, fps, bitrate, tone, !rec::software_only(), &work) {
                Ok(e) => e,
                Err(e) => {
                    log(&format!("encode: open failed {e}"));
                    return;
                }
            };

            // 静态底：渐变 + 棋盘，保证有细节可测画质
            let mut bg = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    let i = ((y * w + x) * 4) as usize;
                    let checker = ((x / 32 + y / 32) % 2) as u8;
                    bg[i] = (x * 255 / w.max(1)) as u8;
                    bg[i + 1] = (y * 255 / h.max(1)) as u8;
                    bg[i + 2] = checker * 180;
                    bg[i + 3] = 255;
                }
            }
            let t0 = Instant::now();
            let mut worst = Duration::ZERO;
            let pool = windows_capture::encoder::VideoBufferPool::default();
            let mut count = 0;
            let mut state = Ok(());
            for i in 0..n {
                let ts = (i as i64) * 10_000_000 / fps as i64;
                enc.observe(ts);
                let due = i == 0 || (i - 1) * samples / n != i * samples / n;
                if let Some(mut lease) = due.then(|| pool.try_acquire()).flatten() {
                    let buf = &mut lease.bytes;
                    buf.clone_from(&bg);
                    let bx = ((i * 7) % w.max(1) as u64) as u32;
                    let by = ((i * 3) % h.max(1) as u64) as u32;
                    for y in by..(by + 96).min(h) {
                        for x in bx..(bx + 96).min(w) {
                            let p = ((y * w + x) * 4) as usize;
                            buf[p..p + 4].copy_from_slice(&[255, 255, 255, 255]);
                        }
                    }
                    // 帧号条码：16 位，每位 16x16，画在缓冲顶部（落到成片底部）
                    for bit in 0..16 {
                        let on = (i >> bit) & 1 == 1;
                        let v = if on { 255u8 } else { 0u8 };
                        for y in 0..16u32 {
                            for x in 0..16u32 {
                                let px = bit as u32 * 16 + x;
                            if px >= w || y >= h { continue; }
                                let p = ((y * w + px) * 4) as usize;
                                buf[p] = v;
                                buf[p + 1] = v;
                                buf[p + 2] = v;
                                buf[p + 3] = 255;
                            }
                        }
                    }
                    let s = Instant::now();
                    if let Err(e) = enc.send_pooled_frame(lease, ts) {
                        state = Err(e.to_string());
                        break;
                    }
                    count += 1;
                    worst = worst.max(s.elapsed());
                }
                if tone {
                    let mut pcm = Vec::new();
                    for j in (i * 48000 / fps as u64)..((i + 1) * 48000 / fps as u64) {
                        let v = (3000.0 * (j as f32 * 440.0 * std::f32::consts::TAU / 48000.0).sin()) as i16;
                        pcm.extend(v.to_le_bytes());
                        pcm.extend(v.to_le_bytes());
                    }
                    if let Err(e) = enc.send_audio_buffer(&pcm) {
                        state = Err(e.to_string());
                        break;
                    }
                }
                let target = Duration::from_nanos((i + 1) * 1_000_000_000 / fps as u64);
                let el = t0.elapsed();
                if target > el {
                    std::thread::sleep(target - el);
                }
            }
            let mux = enc.finish(None).map_err(|e| e.to_string());
            if let Err(e) = output::complete(&work, &out, count, tone, state.and(mux)) {
                log(&format!("encode failed: {e}"));
                return;
            }
            log(&format!(
                "encode done: {}x{}@{} frames={} wall={:.2}s worst_send={:.1}ms",
                w,
                h,
                fps,
                count,
                t0.elapsed().as_secs_f64(),
                worst.as_secs_f64() * 1000.0
            ));
        }
        "capture" => {
            let x: i32 = args[1].parse().unwrap();
            let y: i32 = args[2].parse().unwrap();
            let w: i32 = args[3].parse().unwrap();
            let h: i32 = args[4].parse().unwrap();
            let secs: u32 = args[5].parse().unwrap();
            let out = args[6].clone();
            let want_audio = args.get(7).map(|s| s == "audio").unwrap_or(false);

            let started = Arc::new(AtomicBool::new(false));
            let frame_count = Arc::new(AtomicU64::new(0));
            let dev = if want_audio { audio::probe() } else { None };
            let audio_cfg = dev.map(|m| (m.sample_rate, m.channels));
            log(&format!("capture: rect {x},{y} {w}x{h} secs={secs} audio={:?}", audio_cfg));
            let t_start = Instant::now();
            let fps: u32 = args.get(8).and_then(|v| v.parse().ok()).unwrap_or(60);
            let Ok(monitor) = Monitor::primary() else { return };
            let ctl = match rec::start(
                monitor,
                (x.max(0) as u32, y.max(0) as u32, (x + w).max(0) as u32, (y + h).max(0) as u32),
                out.clone(),
                audio_cfg,
                fps,
                started.clone(),
                frame_count.clone(),
            ) {
                Ok((c, hw)) => {
                    log(&format!("capture: hardware_acceleration={hw}"));
                    c
                }
                Err(e) => {
                    log(&format!("capture: start failed {e}"));
                    return;
                }
            };
            log(&format!("capture: start took {:.0}ms", t_start.elapsed().as_secs_f64() * 1000.0));
            let cb = ctl.callback();
            let stop = Arc::new(AtomicBool::new(false));
            let audio_thread = dev.map(|info| audio::spawn(info, cb.clone(), started.clone(), stop.clone()));

            let t0 = Instant::now();
            std::thread::sleep(Duration::from_secs(secs as u64));
            stop.store(true, Ordering::Relaxed);
            if let Err(e) = rec::finish(ctl, audio_thread, frame_count.clone(), out.clone(), None) {
                log(&format!("capture failed: {e}"));
                return;
            }
            log(&format!(
                "capture done: frames={} wall={:.2}s out={out}",
                frame_count.load(Ordering::Relaxed),
                t0.elapsed().as_secs_f64()
            ));
        }
        "loop" => {
            // 反复起停，看句柄/内存有没有泄漏
            let n: u32 = args[1].parse().unwrap();
            let secs: u32 = args[2].parse().unwrap();
            let dir = args[3].clone();
            for i in 0..n {
                let out = format!("{dir}/loop_{i}.mp4");
                let started = Arc::new(AtomicBool::new(false));
                let frame_count = Arc::new(AtomicU64::new(0));
                let Ok(monitor) = Monitor::primary() else { return };
                let ctl = match rec::start(
                    monitor,
                    (3000, 1200, 3640, 1560),
                    out.clone(),
                    None,
                    60,
                    started.clone(),
                    frame_count.clone(),
                ) {
                    Ok((c, _)) => c,
                    Err(e) => {
                        log(&format!("loop {i}: start failed {e}"));
                        continue;
                    }
                };
                std::thread::sleep(Duration::from_secs(secs as u64));
                if let Err(e) = rec::finish(ctl, None, frame_count.clone(), out, None) {
                    log(&format!("loop failed: {e}"));
                }
                unsafe {
                    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
                    let mut handles = 0u32;
                    let _ = GetProcessHandleCount(GetCurrentProcess(), &mut handles);
                    let cur = GetCurrentProcess();
                    let mut pmc = windows::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS::default();
                    let _ = windows::Win32::System::ProcessStatus::GetProcessMemoryInfo(
                        cur,
                        &mut pmc,
                        std::mem::size_of_val(&pmc) as u32,
                    );
                    log(&format!(
                        "loop {i}: frames={} handles={} ws={}MB",
                        frame_count.load(Ordering::Relaxed),
                        handles,
                        pmc.WorkingSetSize / 1024 / 1024
                    ));
                }
            }
        }
        "update" => {
            // 只查不动：--test update
            match update::latest() {
                Ok(rel) => log(&format!(
                    "update check: latest={} current={} newer={} asset={}",
                    rel.tag,
                    update::CURRENT,
                    update::is_newer(&rel.tag, update::CURRENT),
                    rel.url
                )),
                Err(e) => log(&format!("update check failed: {e}")),
            }
        }
        "update-apply" => {
            // 真升级：下载 → 替换自己
            match update::latest() {
                Ok(rel) if update::is_newer(&rel.tag, update::CURRENT) => {
                    match update::download(&rel.url, &rel.tag) {
                        Ok(path) => {
                            let cur = std::env::current_exe().unwrap_or_default();
                            match update::apply(&path, &cur) {
                                Ok(()) => log(&format!("update apply ok: {} -> {}", rel.tag, cur.display())),
                                Err(e) => log(&format!("update apply failed: {e}")),
                            }
                        }
                        Err(e) => log(&format!("update download failed: {e}")),
                    }
                }
                Ok(rel) => log(&format!("update apply: 已是最新 {}", rel.tag)),
                Err(e) => log(&format!("update check failed: {e}")),
            }
        }
        other => log(&format!("test: unknown mode {other}")),
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // --no-hw:强制软件编码(硬件编码在本机不可用时的兜底开关)
    rec::set_software_only(argv.iter().any(|a| a == "--no-hw"));
    // 升级重启握手：等上一个进程退出，再走正常启动（抢单实例互斥）
    if let Some(i) = argv.iter().position(|a| a == "--wait-for") {
        if let Some(pid) = argv.get(i + 1).and_then(|p| p.parse::<u32>().ok()) {
            unsafe {
                use windows::Win32::System::Threading::{
                    OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
                };
                let t0 = Instant::now();
                match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                    Ok(h) => {
                        let _ = WaitForSingleObject(h, 15_000);
                        let _ = CloseHandle(h);
                        log(&format!("wait-for: pid={pid} 等 {:.2}s", t0.elapsed().as_secs_f64()));
                    }
                    Err(e) => log(&format!("wait-for: 打不开 pid={pid}: {e}")),
                }
            }
        }
    }
    if argv.first().map(|s| s.as_str()) == Some("--test") {
        test_mode(&argv[1..]);
        return;
    }
    // --tray：只驻留托盘，不弹框选（开机自启用）
    TRAY_ONLY.store(argv.iter().any(|a| a == "--tray"), Ordering::Relaxed);
    // --upgrade：启动后立刻走一次自动升级（脚本化/计划任务用）
    let upgrade_now = argv.iter().any(|a| a == "--upgrade");
    let hmodule = unsafe { GetModuleHandleW(None) }.expect("module handle");
    let hinst = HINSTANCE(hmodule.0);

    // 单实例：再次启动只是叫醒已经在托盘里的那个
    unsafe {
        let mtx = CreateMutexW(None, true, w!("Global\\saicord-single-instance"));
        let lasterr = GetLastError();
        log(&format!("main start pid={} mutex_ok={} lasterr={:?}", std::process::id(), mtx.is_ok(), lasterr));
        if lasterr == ERROR_ALREADY_EXISTS {
            match FindWindowW(CLS_TRAY, PCWSTR::null()) {
                Ok(h) => {
                    log(&format!(
                        "second instance: wake {:?} -> {:?}",
                        h.0,
                        PostMessageW(Some(h), WM_APP_START, WPARAM(0), LPARAM(0))
                    ));
                }
                Err(e) => log(&format!("second instance: tray window not found: {e}")),
            }
            return;
        }
    }

    unsafe {
        APP = Some(App {
            hinst,
            tray: HWND::default(),
            hicon: HICON::default(),
            cfg: config::load(),
            overlay: HWND::default(),
            bar: HWND::default(),
            chip: HWND::default(),
            toast: HWND::default(),
            frames: Vec::new(),
            hfont: HFONT::default(),
            hfont_bold: HFONT::default(),
            scale: 1.0,
            mon: RECT::default(),
            monitor: HMONITOR::default(),
            sel: None,
            drag: None,
            dib: None,
            audio_on: true,
            audio_dev: None,
            recording: false,
            selecting: false,
            started_at: Instant::now(),
            output: None,
            ctl: None,
            audio_stop: Arc::new(AtomicBool::new(false)),
            audio_thread: None,
            saving: None,
            quit_after_save: false,
            upgrading: false,
            first_frame: Arc::new(AtomicBool::new(false)),
            frame_count: Arc::new(AtomicU64::new(0)),
            bar_hover: 0,
            timer_pending: false,
            software: false,
        });
        register_classes(app().hinst);
        create_tray();
        register_hotkeys();
        let cur = std::env::current_exe().unwrap_or_default();
        update::cleanup_old(&cur);
        if upgrade_now {
            spawn_upgrade();
        } else if app().cfg.update_check {
            spawn_update_check(6);
        }
        if !TRAY_ONLY.load(Ordering::Relaxed) {
            start_selection();
        }
    }

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn register_classes(hinst: HINSTANCE) {
    let classes: [(PCWSTR, WNDPROC); 6] = [
        (CLS_OVERLAY, Some(overlay_proc)),
        (CLS_BAR, Some(bar_proc)),
        (CLS_CHIP, Some(chip_proc)),
        (CLS_FRAME, Some(frame_proc)),
        (CLS_TOAST, Some(toast_proc)),
        (CLS_TRAY, Some(tray_proc)),
    ];
    for (name, proc) in classes {
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: proc,
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            lpszClassName: name,
            ..Default::default()
        };
        RegisterClassW(&wc);
    }
}

// ---------------------------------------------------------------- tray

unsafe fn make_icon() -> HICON {
    const SIZE: i32 = 32;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let Ok(color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut ptr, None, 0) else {
        return LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
    };
    let px = std::slice::from_raw_parts_mut(ptr as *mut u32, (SIZE * SIZE) as usize);
    let c = (SIZE as f32 - 1.0) / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let d = (dx * dx + dy * dy).sqrt();
            let v = if d <= 6.0 {
                0xFFFF_FFFF
            } else if d <= 14.0 {
                ACCENT
            } else {
                0
            };
            px[(y * SIZE + x) as usize] = v;
        }
    }
    let mask_bits = [0u8; 4 * 32];
    let mask = CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bits.as_ptr() as *const _));
    let info = ICONINFO {
        fIcon: TRUE,
        hbmMask: mask,
        hbmColor: color,
        ..Default::default()
    };
    CreateIconIndirect(&info).unwrap_or_else(|_| {
        LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
    })
}

unsafe fn create_tray() {
    let a = app();
    let Ok(hwnd) = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        CLS_TRAY,
        w!("saicord"),
        WS_OVERLAPPED,
        0,
        0,
        0,
        0,
        None,
        None,
        Some(a.hinst),
        None,
    ) else {
        return;
    };
    a.tray = hwnd;
    a.hicon = make_icon();

    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: a.hicon,
        ..Default::default()
    };
    let tip: Vec<u16> = format!("saicord · {} 框选 / {} 停止", a.cfg.start_hotkey, a.cfg.stop_hotkey)
        .encode_utf16()
        .collect();
    let n = tip.len().min(nid.szTip.len() - 1);
    nid.szTip[..n].copy_from_slice(&tip[..n]);
    if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
        log("Shell_NotifyIcon(NIM_ADD) failed");
    }
}

unsafe fn notify_balloon(title: &str, text: &str) {
    let a = app();
    if a.tray == HWND::default() {
        return;
    }
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: a.tray,
        uID: 1,
        uFlags: NIF_ICON | NIF_INFO,
        hIcon: a.hicon,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    let t: Vec<u16> = title.encode_utf16().collect();
    let n = t.len().min(nid.szInfoTitle.len() - 1);
    nid.szInfoTitle[..n].copy_from_slice(&t[..n]);
    let b: Vec<u16> = text.encode_utf16().collect();
    let n = b.len().min(nid.szInfo.len() - 1);
    nid.szInfo[..n].copy_from_slice(&b[..n]);
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

/// 后台线程:查版本 → 通知 UI
fn spawn_update_check(delay_secs: u64) {
    let tray = app().tray.0 as usize;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(delay_secs));
        loop {
            match update::latest() {
                Ok(rel) => {
                    if update::is_newer(&rel.tag, update::CURRENT) {
                        log(&format!("update: {} 可用({})", rel.tag, update::CURRENT));
                        *UPDATE_READY.lock() = Some((rel.tag.clone(), rel.url.clone()));
                        post_ui(tray, WM_APP_UPDATE, 0);
                    } else {
                        log(&format!("update: 已是最新 {}", update::CURRENT));
                    }
                }
                Err(e) => log(&format!("update: 检查失败 {e}")),
            }
            std::thread::sleep(Duration::from_secs(6 * 3600));
        }
    });
}

/// 后台线程:下载 → 替换自身 → 让 UI 重启
fn spawn_upgrade() {
    let a = app();
    if a.upgrading || a.saving.is_some() || a.recording {
        return;
    }
    a.upgrading = true;
    let tray = a.tray.0 as usize;
    std::thread::spawn(move || {
        let (tag, url) = match UPDATE_READY.lock().clone() {
            Some(v) => v,
            // 手动/脚本触发时还没查过，先查一次
            None => match update::latest() {
                Ok(rel) if update::is_newer(&rel.tag, update::CURRENT) => {
                    log(&format!("update: 手动升级，发现 {}", rel.tag));
                    (rel.tag, rel.url)
                }
                Ok(rel) => {
                    log(&format!("update: 手动升级，已是最新 {}", rel.tag));
                    post_ui(tray, WM_APP_UPGRADE_DONE, 2);
                    return;
                }
                Err(e) => {
                    *UPDATE_ERR.lock() = Some(e.clone());
                    log(&format!("update: 手动升级检查失败 {e}"));
                    post_ui(tray, WM_APP_UPGRADE_DONE, 0);
                    return;
                }
            },
        };
        let ok = match update::download(&url, &tag) {
            Ok(path) => {
                log(&format!("update: 下载完成 {}", path.display()));
                let cur = std::env::current_exe().unwrap_or_default();
                match update::apply(&path, &cur) {
                    Ok(()) => true,
                    Err(e) => {
                        *UPDATE_ERR.lock() = Some(e.clone());
                        log(&format!("update: 替换失败 {e}"));
                        false
                    }
                }
            }
            Err(e) => {
                *UPDATE_ERR.lock() = Some(e.clone());
                log(&format!("update: 下载失败 {e}"));
                false
            }
        };
        post_ui(tray, WM_APP_UPGRADE_DONE, usize::from(ok));
    });
}

unsafe fn register_hotkeys() {
    let a = app();
    if let Some((mods, vk)) = config::parse_hotkey(&a.cfg.start_hotkey) {
        if RegisterHotKey(Some(a.tray), HOTKEY_START, HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0), vk).is_err() {
            log(&format!("start hotkey 注册失败: {}", a.cfg.start_hotkey));
            show_toast(&format!("快捷键 {} 被占用，开始键没生效", a.cfg.start_hotkey));
        }
    } else {
        log(&format!("start hotkey 解析失败: {}", a.cfg.start_hotkey));
        show_toast(&format!("开始键写法不对：{}", a.cfg.start_hotkey));
    }
    if let Some((mods, vk)) = config::parse_hotkey(&a.cfg.stop_hotkey) {
        if RegisterHotKey(Some(a.tray), HOTKEY_STOP, HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0), vk).is_err() {
            log(&format!("stop hotkey 注册失败: {}", a.cfg.stop_hotkey));
            show_toast(&format!("快捷键 {} 被占用，停止键没生效", a.cfg.stop_hotkey));
        }
    } else {
        log(&format!("stop hotkey 解析失败: {}", a.cfg.stop_hotkey));
        show_toast(&format!("停止键写法不对：{}", a.cfg.stop_hotkey));
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let a = app();
    let Ok(menu) = CreatePopupMenu() else { return };
    let recording = a.recording;
    let start_label = util::wide(&format!("开始录制\t{}", a.cfg.start_hotkey));
    let stop_label = util::wide(&format!("停止录制\t{}", a.cfg.stop_hotkey));
    let cfg_label = util::wide("打开配置文件");
    let quit_label = util::wide("退出");
    let tier = match a.cfg.fps {
        0..=45 => "低",
        46..=90 => "中",
        _ => "高",
    };
    let fps_label = util::wide(&format!("帧率：{} {} fps（点击切换）", tier, a.cfg.fps));

    if recording {
        let _ = AppendMenuW(menu, MF_STRING, MENU_STOP, PCWSTR(stop_label.as_ptr()));
    } else {
        let _ = AppendMenuW(menu, MF_STRING, MENU_START, PCWSTR(start_label.as_ptr()));
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    if !recording {
        let _ = AppendMenuW(menu, MF_STRING, MENU_FPS, PCWSTR(fps_label.as_ptr()));
    }
    let pending = UPDATE_READY.lock().clone();
    let up_text = match &pending {
        Some((tag, _)) => format!("升级到 {}（自动下载安装）", tag),
        None => "检查更新".to_string(),
    };
    let up_label = util::wide(&up_text);
    if !recording {
        let id = if pending.is_some() { MENU_UPGRADE } else { MENU_CHECK };
        let _ = AppendMenuW(menu, MF_STRING, id, PCWSTR(up_label.as_ptr()));
    }
    let _ = AppendMenuW(menu, MF_STRING, MENU_CONFIG, PCWSTR(cfg_label.as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, PCWSTR(quit_label.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, pt.x, pt.y, None, hwnd, None).0;
    let _ = DestroyMenu(menu);

    match cmd as usize {
        MENU_START => start_selection(),
        MENU_STOP => stop_record(),
        MENU_FPS => {
            let a = app();
            a.cfg.fps = match a.cfg.fps {
                ..=45 => 60,
                46..=90 => 120,
                _ => 30,
            };
            config::save(&a.cfg);
            let tier = match a.cfg.fps {
                ..=45 => "低",
                46..=90 => "中",
                _ => "高",
            };
            show_toast(&format!("帧率：{} {} fps（下次录制生效）", tier, a.cfg.fps));
        }
        MENU_UPGRADE => {
            show_toast("正在下载新版本…");
            spawn_upgrade();
        }
        MENU_CHECK => {
            show_toast("正在检查更新…");
            let tray = app().tray.0 as usize;
            std::thread::spawn(move || {
                let message = match update::latest() {
                    Ok(rel) if update::is_newer(&rel.tag, update::CURRENT) => {
                        *UPDATE_READY.lock() = Some((rel.tag, rel.url));
                        post_ui(tray, WM_APP_UPDATE, 0);
                        return;
                    }
                    Ok(_) => format!("已是最新版本 {}", update::CURRENT),
                    Err(e) => format!("检查失败：{e}"),
                };
                *CHECK_MESSAGE.lock() = Some(message);
                post_ui(tray, WM_APP_CHECK_DONE, 0);
            });
        }
        MENU_CONFIG => open_config(),
        MENU_QUIT => quit_app(),
        _ => {}
    }
}

unsafe fn open_config() {
    let p = config::path();
    if !p.exists() {
        config::save(&app().cfg);
    }
    let path = util::wide(&p.to_string_lossy());
    let verb = util::wide("open");
    ShellExecuteW(
        None,
        PCWSTR(verb.as_ptr()),
        PCWSTR(path.as_ptr()),
        PCWSTR::null(),
        PCWSTR::null(),
        SW_SHOWNORMAL,
    );
}

unsafe fn quit_app() {
    let a = app();
    if a.recording || a.saving.is_some() {
        a.quit_after_save = true;
        stop_record();
        return;
    }
    if a.tray != HWND::default() {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: a.tray,
            uID: 1,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        let _ = DestroyWindow(a.tray);
        a.tray = HWND::default();
    }
    PostQuitMessage(0);
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wp.0 == 3 => {
            poll_recording();
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            if app().recording {
                finish_record(Some("显示设置已变化"));
            } else if app().selecting || app().bar != HWND::default() {
                cancel_selection();
            }
            LRESULT(0)
        }
        WM_APP_START => {
            start_selection();
            LRESULT(0)
        }
        WM_APP_TRAY => {
            match lp.0 as u32 {
                WM_LBUTTONUP => start_selection(),
                WM_RBUTTONUP => show_tray_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            match wp.0 as i32 {
                HOTKEY_START => start_selection(),
                HOTKEY_STOP => stop_record(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_UPDATE => {
            if app().recording {
                return LRESULT(0);
            }
            let tag = UPDATE_READY.lock().as_ref().map(|(t, _)| t.clone()).unwrap_or_default();
            notify_balloon(
                &format!("saicord {} 可用", tag),
                "在托盘图标上右键，点「升级」就会自动下载并重启。",
            );
            show_toast(&format!("新版本 {}：右键托盘图标选「升级」", tag));
            LRESULT(0)
        }
        WM_APP_CHECK_DONE => {
            if let Some(text) = CHECK_MESSAGE.lock().take() {
                show_toast(&text);
            }
            LRESULT(0)
        }
        WM_APP_UPGRADE_DONE => {
            app().upgrading = false;
            if wp.0 == 2 {
                show_toast("已是最新版本");
            } else if wp.0 == 1 {
                show_toast("升级完成，正在重启…");
                // 新进程要等旧进程彻底退出再抢单实例互斥，否则会被判成
                // 「第二个实例」直接退出。用 --wait-for <pid> 做握手，不经过 shell。
                let cur = std::env::current_exe().unwrap_or_default();
                match std::process::Command::new(&cur)
                    .arg("--tray")
                    .arg("--wait-for")
                    .arg(std::process::id().to_string())
                    .spawn()
                {
                    Ok(p) => log(&format!("update: 已启动新进程 pid={}", p.id())),
                    Err(e) => log(&format!("update: 启动新进程失败 {e}")),
                }
                std::thread::sleep(Duration::from_millis(200));
                quit_app();
            } else {
                let e = UPDATE_ERR.lock().clone().unwrap_or_else(|| "未知错误".into());
                show_toast(&format!("升级失败：{e}"));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------- selection

fn cursor_point() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

unsafe fn monitor_under_cursor() -> Option<(RECT, HMONITOR)> {
    let hmon = MonitorFromPoint(cursor_point(), MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO::default();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(hmon, &mut mi).as_bool().then_some((mi.rcMonitor, hmon))
}

unsafe fn make_fonts() {
    let a = app();
    let px = s(15);
    for font in [a.hfont, a.hfont_bold] {
        if font != HFONT::default() {
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }
    a.hfont = CreateFontW(
        -px,
        0,
        0,
        0,
        FW_NORMAL.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        DEFAULT_PITCH.0 as u32,
        w!("Microsoft YaHei UI"),
    );
    a.hfont_bold = CreateFontW(
        -px,
        0,
        0,
        0,
        FW_SEMIBOLD.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        DEFAULT_PITCH.0 as u32,
        w!("Microsoft YaHei UI"),
    );
}

unsafe fn start_selection() {
    let a = app();
    if a.saving.is_some() {
        show_toast("录屏正在保存，请稍候");
        return;
    }
    if a.recording || a.selecting || a.bar != HWND::default() || a.upgrading {
        return;
    }
    open_overlay();
}

unsafe fn open_overlay() {
    let Some((mon, monitor)) = monitor_under_cursor() else {
        notify_balloon("无法框选", "未找到指针所在的显示器");
        return;
    };
    let w = mon.right - mon.left;
    let h = mon.bottom - mon.top;

    let a = app();
    if a.overlay != HWND::default() {
        let _ = DestroyWindow(a.overlay);
        a.overlay = HWND::default();
    }
    a.mon = mon;
    a.monitor = monitor;
    a.sel = None;
    a.drag = None;
    a.selecting = true;

    let screen = GetDC(None);
    let mem = CreateCompatibleDC(Some(screen));
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut ptr, None, 0).expect("dib");
    let old = SelectObject(mem, HGDIOBJ(bmp.0));
    ReleaseDC(None, screen);

    a.dib = Some(Dib { hdc: mem, bmp, old, ptr: ptr as *mut u32, w, h });

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        CLS_OVERLAY,
        w!(""),
        WS_POPUP,
        mon.left,
        mon.top,
        w,
        h,
        None,
        None,
        Some(a.hinst),
        None,
    )
    .expect("overlay window");
    a.overlay = hwnd;

    let dpi = GetDpiForWindow(hwnd);
    a.scale = if dpi >= 96 { dpi as f32 / 96.0 } else { 1.0 };
    make_fonts();

    paint_overlay();
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
    let _ = SetFocus(Some(hwnd));
}

unsafe fn cancel_selection() {
    let a = app();
    a.selecting = false;
    a.sel = None;
    a.drag = None;
    if a.overlay != HWND::default() {
        let _ = DestroyWindow(a.overlay);
        a.overlay = HWND::default();
    }
    if a.bar != HWND::default() {
        let _ = DestroyWindow(a.bar);
        a.bar = HWND::default();
    }
    destroy_frames();
    free_dib();
}

/// 选完就把遮罩位图还掉：4K 屏上它一个人就占 31.6 MB。
unsafe fn free_dib() {
    let a = app();
    if let Some(dib) = a.dib.take() {
        let _ = SelectObject(dib.hdc, dib.old);
        let _ = DeleteObject(HGDIOBJ(dib.bmp.0));
        let _ = DeleteDC(dib.hdc);
    }
}

unsafe fn paint_overlay() {
    let a = app();
    let Some(dib) = a.dib.as_ref() else { return };
    let (w, h) = (dib.w, dib.h);
    let px = std::slice::from_raw_parts_mut(dib.ptr, (w * h) as usize);
    px.fill(DIM);

    if let Some(sel) = a.sel {
        let l = (sel.left - a.mon.left).clamp(0, w);
        let t = (sel.top - a.mon.top).clamp(0, h);
        let r = (sel.right - a.mon.left).clamp(0, w);
        let b = (sel.bottom - a.mon.top).clamp(0, h);
        if r > l && b > t {
            for y in t..b {
                let row = (y * w) as usize;
                px[row + l as usize..row + r as usize].fill(0);
            }
            let edge = (2.0 * a.scale).round() as i32;
            for y in t..b {
                let row = (y * w) as usize;
                let (a0, a1) = (l.max(0) as usize, (l + edge).min(r) as usize);
                if a1 > a0 {
                    px[row + a0..row + a1].fill(ACCENT);
                }
                let (b0, b1) = ((r - edge).max(l) as usize, r as usize);
                if b1 > b0 {
                    px[row + b0..row + b1].fill(ACCENT);
                }
            }
            for y in [t, (b - edge).max(t)] {
                for yy in y..(y + edge).min(b) {
                    let row = (yy * w) as usize;
                    px[row + l as usize..row + r as usize].fill(ACCENT);
                }
            }
        }
    }

    let screen = GetDC(None);
    let pt_dst = POINT {
        x: a.mon.left,
        y: a.mon.top,
    };
    let size = SIZE { cx: w, cy: h };
    let pt_src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let ulw = UpdateLayeredWindow(
        a.overlay,
        Some(screen),
        Some(&pt_dst),
        Some(&size),
        Some(dib.hdc),
        Some(&pt_src),
        COLORREF(0),
        Some(&blend),
        ULW_ALPHA,
    );
    if let Err(e) = ulw {
        log(&format!("UpdateLayeredWindow failed: {e}"));
    }
    ReleaseDC(None, screen);
}

fn lparam_point(l: LPARAM) -> POINT {
    let x = (l.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((l.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    POINT { x, y }
}

unsafe fn draw_label(hdc: HDC, text: &str, rect: &mut RECT, bold: bool, color: COLORREF) {
    let a = app();
    let font = if bold { a.hfont_bold } else { a.hfont };
    let old = SelectObject(hdc, HGDIOBJ(font.0));
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, color);
    let mut buf = util::wide(text);
    DrawTextW(hdc, &mut buf, rect, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    SelectObject(hdc, old);
}

unsafe fn fill(hdc: HDC, rect: &RECT, color: COLORREF) {
    let brush = CreateSolidBrush(color);
    FillRect(hdc, rect, brush);
    let _ = DeleteObject(HGDIOBJ(brush.0));
}

unsafe fn round_window(hwnd: HWND, w: i32, h: i32, r: i32) {
    let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, r, r);
    SetWindowRgn(hwnd, Some(rgn), true);
}

// ---------------------------------------------------------------- overlay

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let p = lparam_point(lp);
            let a = app();
            let screen = POINT { x: a.mon.left + p.x, y: a.mon.top + p.y };
            a.drag = Some(screen);
            a.sel = Some(RECT { left: screen.x, top: screen.y, right: screen.x + 1, bottom: screen.y + 1 });
            paint_overlay();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let p = lparam_point(lp);
            let a = app();
            if let Some(origin) = a.drag {
                let screen = POINT { x: a.mon.left + p.x, y: a.mon.top + p.y };
                a.sel = Some(RECT {
                    left: origin.x.min(screen.x),
                    top: origin.y.min(screen.y),
                    right: origin.x.max(screen.x),
                    bottom: origin.y.max(screen.y),
                });
                paint_overlay();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let a = app();
            a.drag = None;
            let min = s(32);
            let ok = a
                .sel
                .map(|sel| (sel.right - sel.left) >= min && (sel.bottom - sel.top) >= min)
                .unwrap_or(false);
            if ok {
                let sel = a.sel.unwrap();
                a.selecting = false;
                if a.overlay != HWND::default() {
                    let _ = DestroyWindow(a.overlay);
                    a.overlay = HWND::default();
                }
                free_dib();
                destroy_frames();
                a.audio_dev = audio::probe();
                create_frame(sel);
                show_bar();
            } else {
                cancel_selection();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP | WM_MBUTTONUP => {
            cancel_selection();
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wp.0 == 0x1B {
                cancel_selection();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------- toolbar

unsafe fn show_bar() {
    let a = app();
    let Some(sel) = a.sel else { return };
    let (bw, bh) = (bar_w(), bar_h());
    let mut x = sel.right - bw;
    let mut y = sel.bottom + s(12);
    if y + bh > a.mon.bottom {
        y = sel.bottom - bh - s(12);
    }
    if y < a.mon.top {
        y = sel.top + s(12);
    }
    if x < a.mon.left {
        x = a.mon.left + s(8);
    }

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        CLS_BAR,
        w!(""),
        WS_POPUP,
        x,
        y,
        bw,
        bh,
        None,
        None,
        Some(a.hinst),
        None,
    )
    .expect("bar");
    a.bar = hwnd;
    round_window(hwnd, bw, bh, s(12));
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let (bw, bh) = (bar_w(), bar_h());
            let full = RECT { left: 0, top: 0, right: bw, bottom: bh };
            fill(hdc, &full, C_BG);

            let a = app();
            let pad = s(6);
            let mut r = RECT { left: s(8), top: pad, right: s(96), bottom: bh - pad };
            if a.bar_hover == 1 {
                fill(hdc, &r, C_HOVER);
            }
            draw_label(hdc, "● 开始", &mut r, true, C_ACCENT);

            let mut r = RECT { left: s(100), top: pad, right: s(196), bottom: bh - pad };
            if a.bar_hover == 2 {
                fill(hdc, &r, C_HOVER);
            }
            let audio_text = if a.audio_dev.is_none() {
                "无音频设备"
            } else if a.audio_on {
                "系统声 开"
            } else {
                "系统声 关"
            };
            draw_label(hdc, audio_text, &mut r, false, C_MUTED);

            let mut r = RECT { left: s(200), top: pad, right: bw - s(8), bottom: bh - pad };
            if a.bar_hover == 3 {
                fill(hdc, &r, C_HOVER);
            }
            draw_label(hdc, "✕", &mut r, false, C_MUTED);

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let p = lparam_point(lp);
            let zone = if (s(8)..s(96)).contains(&p.x) {
                1
            } else if (s(100)..s(196)).contains(&p.x) {
                2
            } else if (s(200)..bar_w() - s(8)).contains(&p.x) {
                3
            } else {
                0
            };
            let a = app();
            if a.bar_hover != zone {
                a.bar_hover = zone;
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let p = lparam_point(lp);
            let a = app();
            if hwnd != a.bar || a.recording || a.saving.is_some() {
                return LRESULT(0);
            }
            if (s(8)..s(96)).contains(&p.x) {
                begin_record();
            } else if (s(100)..s(196)).contains(&p.x) {
                a.audio_on = !a.audio_on;
                let _ = InvalidateRect(Some(hwnd), None, false);
            } else if (s(200)..bar_w() - s(8)).contains(&p.x) {
                cancel_selection();
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wp.0 == 0x1B {
                cancel_selection();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------- recording

// 使用 Win32 的物理像素矩形；负虚拟桌面坐标也是有效坐标。
// H.264 奇数尺寸只向内收一像素，不能包含录制边框。
fn local_crop(mon: RECT, sel: RECT) -> Option<(u32, u32, u32, u32)> {
    if sel.left < mon.left
        || sel.right > mon.right
        || sel.top < mon.top
        || sel.bottom > mon.bottom
        || sel.right <= sel.left
        || sel.bottom <= sel.top
    {
        return None;
    }
    let x = (sel.left - mon.left) as u32;
    let y = (sel.top - mon.top) as u32;
    let w = ((sel.right - sel.left) as u32) & !1;
    let h = ((sel.bottom - sel.top) as u32) & !1;
    (w >= 2 && h >= 2).then_some((x, y, x + w, y + h))
}

#[cfg(test)]
mod geometry_tests {
    use super::*;
    #[test]
    fn negative_origin_and_odd_extent() {
        let m = RECT { left: -3840, top: -200, right: 0, bottom: 1960 };
        let s = RECT { left: -3001, top: 0, right: -100, bottom: 1081 };
        assert_eq!(local_crop(m, s), Some((839, 200, 3739, 1280)));
        assert!(local_crop(m, RECT { right: 1, ..s }).is_none());
        assert!(local_crop(m, RECT { bottom: -1, ..s }).is_none());
        assert!(local_crop(RECT { bottom: 720, ..m }, s).is_none());
    }
}

unsafe fn begin_record() {
    let a = app();
    let Some(sel) = a.sel else { return };
    if a.recording || a.saving.is_some() || a.upgrading || a.bar == HWND::default() {
        return;
    }
    let mut mi = MONITORINFO::default();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let Some(crop) = local_crop(a.mon, sel)
        .filter(|_| GetMonitorInfoW(a.monitor, &mut mi).as_bool() && mi.rcMonitor == a.mon)
    else {
        cancel_selection();
        show_toast("显示设置已变化，请重新框选");
        return;
    };
    let out = match output::destination() {
        Ok(out) => out,
        Err(e) => {
            show_toast(&e);
            return;
        }
    };
    if sel.right - sel.left < 160 || sel.bottom - sel.top < 64 {
        show_toast("选区太小：至少 160×64 像素");
        return;
    }
    if SetTimer(Some(a.tray), 3, 250, None) == 0 {
        show_toast("无法启动录制状态监测，请重试");
        return;
    }
    let _ = DestroyWindow(a.bar);
    a.bar = HWND::default();

    if a.audio_on {
        a.audio_dev = audio::probe();
    }
    let audio_cfg = if a.audio_on { a.audio_dev.map(|m| (m.sample_rate, m.channels)) } else { None };
    a.first_frame = Arc::new(AtomicBool::new(false));
    a.frame_count = Arc::new(AtomicU64::new(0));

    if a.toast != HWND::default() {
        let _ = DestroyWindow(a.toast);
    }
    a.started_at = Instant::now();
    a.timer_pending = true;
    a.recording = true;
    if a.frames.is_empty() {
        create_frame(sel);
    }
    create_chip(sel);

    match rec::start(
        Monitor::from_raw_hmonitor(a.monitor.0),
        crop,
        out.clone(),
        audio_cfg,
        a.cfg.fps,
        a.first_frame.clone(),
        a.frame_count.clone(),
    ) {
        Ok((ctl, hw)) => {
            let cb = ctl.callback();
            a.ctl = Some(ctl);
            a.output = Some(out);
            a.audio_stop = Arc::new(AtomicBool::new(false));
            a.software = !hw;
            if !hw {
                log(if rec::software_only() {
                    "已指定软件编码"
                } else {
                    "硬件不可用，改为软件编码"
                });
            }
            if a.audio_on && audio_cfg.is_none() {
                log("系统声不可用，本次只录画面");
            }

            if let Some(info) = a.audio_dev.filter(|_| a.audio_on) {
                let handle = audio::spawn(info, cb, a.first_frame.clone(), a.audio_stop.clone());
                a.audio_thread = Some(handle);
            }
        }
        Err(e) => {
            let _ = KillTimer(Some(a.tray), 3);
            log(&format!("rec start failed: {e}"));
            a.recording = false;

            destroy_frames();
            if a.chip != HWND::default() {
                let _ = DestroyWindow(a.chip);
                a.chip = HWND::default();
            }
            show_toast(&format!("启动录制失败：{e}"));
        }
    }
}

unsafe fn destroy_frames() {
    let a = app();
    for hwnd in a.frames.drain(..) {
        let _ = DestroyWindow(hwnd);
    }
}

unsafe fn create_frame(sel: RECT) {
    let a = app();
    let t = s(3);
    let rects = [
        (sel.left - t, sel.top - t, sel.right - sel.left + t * 2, t),
        (sel.left - t, sel.bottom, sel.right - sel.left + t * 2, t),
        (sel.left - t, sel.top, t, sel.bottom - sel.top),
        (sel.right, sel.top, t, sel.bottom - sel.top),
    ];
    for (x, y, w, h) in rects {
        if let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            CLS_FRAME,
            w!(""),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(a.hinst),
            None,
        ) {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            a.frames.push(hwnd);
        }
    }
}

unsafe fn create_chip(sel: RECT) {
    let a = app();
    let w = s(208);
    let h = s(38);
    let mut y = sel.top - h - s(10);
    if y < a.mon.top {
        y = sel.bottom + s(10);
    }
    // 接近全屏时只保留托盘和停止键，不把计时条挤进录制区或别的屏幕。
    if y + h > a.mon.bottom {
        return;
    }
    let x = sel.left.clamp(a.mon.left, (a.mon.right - w).max(a.mon.left));
    if let Ok(hwnd) = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        CLS_CHIP,
        w!(""),
        WS_POPUP,
        x,
        y,
        w,
        h,
        None,
        None,
        Some(a.hinst),
        None,
    ) {
        a.chip = hwnd;
        round_window(hwnd, w, h, s(10));
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), 1, 250, None);
    }
}

unsafe fn stop_record() {
    finish_record(None);
}

unsafe fn finish_record(interruption: Option<&'static str>) {
    let a = app();
    if !a.recording {
        return;
    }
    a.recording = false;
    a.audio_stop.store(true, Ordering::Release);
    let sound = a.audio_thread.take();
    let ctl = a.ctl.take();
    let out = a.output.take();
    let frames = a.frame_count.clone();
    let silent = a.audio_on && sound.is_none();
    a.saving = Some(std::thread::spawn(move || {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        let com = CoInitializeEx(None, COINIT_MULTITHREADED);
        let result = match (ctl, out) {
            (Some(ctl), Some(out)) => rec::finish(ctl, sound, frames, out, interruption).map(|(path, warning)| {
                let name = std::path::Path::new(&path).file_name().unwrap_or_default().to_string_lossy();
                let saved = if silent { "已保存（系统声不可用）" } else { "已保存到桌面" };
                match warning {
                    Some(note) => format!("{saved}，{note}"),
                    None => format!("{saved}：{name}"),
                }
            }),
            _ => Err("录制会话不完整".into()),
        };
        if com.is_ok() {
            CoUninitialize();
        }
        result
    }));
    destroy_frames();
    if a.chip != HWND::default() {
        let _ = DestroyWindow(a.chip);
        a.chip = HWND::default();
    }
    a.sel = None;
}

unsafe fn poll_recording() {
    let a = app();
    if a.recording {
        let error = if a.ctl.as_ref().is_some_and(|ctl| ctl.is_finished()) {
            Some("采集提前退出")
        } else if a.audio_thread.as_ref().is_some_and(|h| h.is_finished()) {
            Some("系统声采集中断")
        } else if !a.first_frame.load(Ordering::Acquire) && a.started_at.elapsed() > Duration::from_secs(12) {
            Some("启动超时，未收到首帧")
        } else if a.ctl.as_ref().is_some_and(|ctl| {
            let cb = ctl.callback();
            let ended =
                cb.try_lock().is_some_and(|rec| rec.encoder.as_ref().is_some_and(|e| e.worker_ended()));
            ended
        }) {
            Some("编码器提前退出")
        } else {
            None
        };
        if error.is_some() {
            finish_record(error);
        }
    } else if a.saving.as_ref().is_some_and(|h| h.is_finished()) {
        let _ = KillTimer(Some(a.tray), 3);
        let result =
            a.saving.take().unwrap().join().unwrap_or_else(|_| Err("封装线程异常，已保留临时文件".into()));
        match result {
            Ok(msg) => {
                log(&msg);
                show_toast(&msg);
            }
            Err(e) => {
                log(&format!("保存异常：{e}"));
                show_toast(&format!("保存异常：{e}"));
            }
        }
        if a.quit_after_save {
            quit_app();
        }
    }
}

unsafe extern "system" fn chip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let (w, h) = (s(208), s(38));
            let full = RECT { left: 0, top: 0, right: w, bottom: h };
            fill(hdc, &full, C_BG);
            let a = app();
            // 编码器要 ~1s 才出第一帧：这之前显示「启动中」，计时从第一帧开始
            let ready = a.first_frame.load(Ordering::Relaxed);
            if ready && a.timer_pending {
                a.started_at = Instant::now();
                a.timer_pending = false;
            }
            let label = if ready {
                format!("● {}", util::mmss(a.started_at.elapsed().as_secs()))
            } else {
                "● 启动中".to_string()
            };
            let mut r = RECT { left: s(10), top: 0, right: s(96), bottom: h };
            draw_label(hdc, &label, &mut r, true, C_ACCENT);
            let mut r = RECT { left: s(96), top: 0, right: w - s(8), bottom: h };
            let hint = if a.software {
                format!("软编 · {}", a.cfg.stop_hotkey)
            } else {
                format!("{} 停止", a.cfg.stop_hotkey)
            };
            draw_label(hdc, &hint, &mut r, false, C_MUTED);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER => {
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            stop_record();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn frame_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut r = RECT::default();
            let _ = GetClientRect(hwnd, &mut r);
            fill(hdc, &r, C_ACCENT);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------- toast

unsafe fn show_toast(text: &str) {
    let a = app();
    if a.recording {
        log(text);
        return;
    }
    if a.toast != HWND::default() {
        let _ = DestroyWindow(a.toast);
    }
    let w = s(460);
    let h = s(64);
    let x = a.mon.left + (a.mon.right - a.mon.left - w) / 2;
    let y = a.mon.bottom - s(160);
    if let Ok(hwnd) = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        CLS_TOAST,
        w!(""),
        WS_POPUP,
        x,
        y,
        w,
        h,
        None,
        None,
        Some(a.hinst),
        None,
    ) {
        a.toast = hwnd;
        let ptr = Box::into_raw(Box::new(util::wide(text)));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        round_window(hwnd, w, h, s(14));
        let _ = ShowWindow(hwnd, SW_SHOW);
        SetTimer(Some(hwnd), 2, 2600, None);
    }
}

unsafe extern "system" fn toast_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let (w, h) = (s(460), s(64));
            let full = RECT { left: 0, top: 0, right: w, bottom: h };
            fill(hdc, &full, C_BG);
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Vec<u16>;
            if !ptr.is_null() {
                let mut buf = (*ptr).clone();
                let a = app();
                let old = SelectObject(hdc, HGDIOBJ(a.hfont.0));
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, C_TEXT);
                let mut r = RECT { left: s(16), top: 0, right: w - s(16), bottom: h };
                DrawTextW(
                    hdc,
                    &mut buf,
                    &mut r,
                    DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                SelectObject(hdc, old);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut Vec<u16>;
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
            }
            if app().toast == hwnd {
                app().toast = HWND::default();
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_TIMER => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
