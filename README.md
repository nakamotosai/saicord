# saicord

**框选 → 开始 → 自动出片到桌面。** Windows 上的极简区域录屏，Rust 原生实现。

没有编辑器、没有设备选择、没有设置页、没有开机自启。双击就跑，F9 停，视频已经在桌面上了。

```
双击 saicord.exe（或按 F8）
  └─ 拖出要录的矩形
       └─ 点「● 开始」
            └─ F9 停止
                 └─ 桌面\录屏_20261102_104139.mp4
                      └─ 回到托盘，随时再来一次
```

Esc / 右键 = 取消框选，回托盘。

## 为什么又一个录屏工具

saicord 是一个 Rust 原生的单进程工具。只保留一条链路：**抓屏 → 编码 → 落盘**。实际资源占用受选区大小、帧率、编码器和机器负载影响。

## 功能

- 拖拽框选任意矩形区域，实时显示尺寸
- 录制期间**选区边框常亮**（画在选区外侧，不会进画面）
- 系统声音（扬声器 loopback）开关，音画同步起算
- F9 或点计时条停止，自动保存到桌面
- 按显示器 DPI 缩放整套界面（200% 下按钮不会变小）
- Esc / 右键随时取消

## 托盘与快捷键

右下角托盘图标：左键单击 = 开始框选；右键菜单 = 开始录制 / 停止录制 / 打开配置文件 / 退出。录制完自动回到托盘，不会退出。

快捷键写在 `%APPDATA%\saicord\config.txt`，改完重启生效：

```
# 键名写法：Ctrl / Alt / Shift / Win 用 + 连接
fps          = 60      # 三档：30=低 / 60=中 / 120=高
update_check = on      # 启动时查新版本，on / off
start_hotkey = F8
stop_hotkey  = F9
```

帧率也可以在托盘右键菜单里点「帧率」循环切换（30 → 60 → 120），会写回配置文件，下次录制生效。新配置默认 **60 fps**，已有配置（含 120 fps）不自动修改。录制大区域影响流畅性时，可切到 30 或 60 fps。

支持 `F8`、`F9`、`Shift+F8`、`Ctrl+Alt+R`、单字母等。工具条上的提示会跟着变。

单实例：再双击一次 exe 不会起第二个进程，而是把托盘里的那个叫出来开始框选。

`saicord.exe --tray` 只驻留托盘、不弹框选（适合开机自启）。

## 自动更新

启动 6 秒后自动查一次 GitHub 最新 release（之后每 6 小时一次）。有新版本时：

1. 右下角弹系统通知，屏幕下方弹一条提示；
2. 托盘右键菜单多出一项「**升级到 vX.Y.Z（自动下载安装）**」；
3. 点它就下载官方 exe → 把正在运行的自己改名备份 → 换上新文件 → 自动重启，下次启动清掉备份。

想关掉：配置里 `update_check = off`。托盘菜单里的「检查更新」可随时手动查一次。

命令行也可以直接升级：`saicord.exe --upgrade`（启动后立刻查+下载+替换+重启，适合计划任务）。

## 技术栈

| 环节 | 实现 |
|---|---|
| 抓屏 | Windows Graphics Capture（D3D11 侧 `CopySubresourceRegion` 裁切，只回读选区） |
| 编码 | Media Foundation Sink Writer；H.264 可变帧率 + 可选 AAC，MP4 封装 |
| 音频 | WASAPI loopback 采默认播放设备，共享音频引擎转换成 48 kHz 双声道 PCM16 |
| 选区遮罩 | 分层窗口 + per-pixel alpha（`UpdateLayeredWindow`） |
| 界面 | 原生 Win32，无 GUI 框架 |

零第三方运行时依赖，不打包 ffmpeg，不需要 Node。

## 构建

```bash
cargo build --release
# target/release/saicord.exe
```

需要 Rust 1.85+(依赖 `windows-capture` 使用 edition 2024)和 MSVC 工具链。

## 录制与保存

- 先按时间戳节流，再申请两个可复用的像素缓冲槽之一。编码跟不上时跳过新帧，保留原时间轴，不累积历史画面。两个槽只限制待处理像素数据，并非整个进程的内存上限。
- 采用可变帧率（VFR）：按实帧时间戳和持续时间写入，禁用视频处理器自动补帧，帧率档位与原码率策略不变。编码过慢时会丢失部分画面，不能靠封装补回来。若丢帧明显，保存通知会报告实帧速率和跳帧数。
- 有声录屏中若画面长时间静止，为让音视频持续交错写入，平时每半秒续写一张静帧，音频积压时暂增至每秒最多五张。日志单列静帧，不计入真实送帧数。
- F9 后后台封装并检查轨道、时长，再改名为正式文件。在录制和保存期间不能重复开始；退出会等封装完成。选区外放不下计时条时用停止快捷键或托盘菜单。
- 同名已有文件不会被覆盖。遇到磁盘写入、采集、音频或校验错误时，非空的 `*.partial.mp4` 留在目标目录，未封装完成的文件不保证能播放。先复制临时文件再尝试修复。
- 系统声音始终是电脑播放声，不包含麦克风。若启录前无法打开设备，保存提示会标记为无系统声。

## 排障

- **起录那一下弹「启动录制失败」**:日志在 `%LOCALAPPDATA%\saicord\saicord.log`。saicord 优先用 GPU 硬件编码(Media Foundation),遇到不支持的编码配置时会**尝试软件编码**，计时条标明「软编」。磁盘、选区等问题不重试。
- 从 0.6.4 起优先将 GPU 上的选区纹理直接交给支持 D3D11 的硬件编码器，避免在采集回调同步回读、逐行翻转。结束日志 capture GPU=true 表示使用直交；false 表示本次走兼容路径。硬编本身不等于直交。日志的耗时只覆盖裁切和交给写线程，DWM 是全桌面汇总，均不能单独证明操作是否流畅。不会调整现有帧率与码率。
- `--no-hw` 直接强制软件编码(硬件编码在这台机器上不可用时用):`saicord.exe --no-hw`。
- 日志中的硬件许可不代表硬件一定启用。MF sink 中 software-only 表示强制软件模式，hardware 表示读到硬件标识，auto/unconfirmed 表示无法从系统确认。部分高分辨率 120 fps 模式需要 H.264 Level 6 支持。
- 想恢复硬件编码:日志里出现 `0xC00D6D60` / `0xC00D715F` 时说明本机 MF 的硬件编码被系统的 GRL 拦住了。把 `C:\Windows\WinSxS\amd64_microsoft-windows-mfgrl_*\Active.GRL` 与 `Pending.GRL` 复制到 `%ProgramData%\Microsoft\MF\`(需管理员,立即生效),再重启 saicord。
- `vendor/windows-capture/`:上游 2.0.1 的本地补丁(给编码器加软件编码开关),原因与升级重打步骤见 `vendor/windows-capture/PATCH.md`。

## 已知限制

- 只覆盖光标所在的显示器；跨屏框选不支持
- 框选至少 32×32 逻辑像素，编码要求至少 160×64 物理像素；奇数宽高向内收至偶数
- 只录系统声音（扬声器），不录麦克风；两者不做混音
- 停止支持快捷键 / 点击计时条 / 托盘菜单

## Roadmap

- [ ] 麦克风采集（与系统声二选一，不混音）
- [ ] 多显示器 / 跨屏选区
- [ ] 保存目录可配置
- [ ] 录制后「打开所在文件夹」

## English

New profiles default to 60 fps; existing settings are preserved. On supported devices, cropped D3D11 textures are passed directly to Media Foundation without a CPU readback. Unsupported configurations retain the compatibility path. Capture skips frames before copying when both video slots are busy. Saving is asynchronous. Non-empty partial files remain available after errors and existing recordings are never overwritten.

Minimal region screen recorder for Windows. Drag a rectangle, press start, press F9, get an MP4 with system audio on your Desktop. Built in Rust on Windows Graphics Capture + Media Foundation — no Electron, no ffmpeg, no editor UI.

The MP4 uses variable frame rate and real capture timestamps, not interpolated frames. Long static passages with audio may include a held frame every half second (up to five per second while draining queued audio) to keep muxing responsive. The original capture target and bitrate tiers are unchanged. Hardware acceleration is requested when available, not guaranteed.

## 合成回归 / Synthetic checks

开发机可执行以下检查：仅编码程序生成的动态条码和测试音，用 ffprobe 与 ffmpeg 解码对照帧号、顺序、时间戳与音轨时长。**不会录制桌面或系统声音**，也不替代实际 WGC、硬编码与 F9 验收。需 Python、ffprobe、ffmpeg，仅用于开发测试。

```powershell
cargo test --release
cargo build --release
python tests/verify_pacing.py target/release/saicord.exe
```

另有一项需在 GPU 空闲且驱动支持 D3D11 硬编时单独运行的对照测试。先执行 cargo test --release，再将下方最后一个参数替换为本次生成的测试二进制（target/release/deps 下，非正式版）。默认用 640×360；可加 --large 用 4K 合成源裁出 2324×1506、120 fps、1 秒。用 --mode cpu 对比旧回读路径，仍允许硬编。检查帧号、方向、时间戳和音轨；吞吐只代表这条合成链，非整桌面实测。

    python tests/verify_gpu.py --mode gpu target/release/deps/saicord-<hash>.exe

## 许可

MIT

## 已知限制

- 硬件编码器要求选区不小于约 145×49 像素，界面已限制为 160×64
- 帧率是目标而非保证；高负载时优先保持操作流畅，日志分别记录主动节流和编码积压造成的跳帧
- 点「开始」到真正出画面约 1 秒（编码器初始化），这段时间计时条显示「启动中」且不计时
- 关闭声音时仅写视频，不创建空音轨。
