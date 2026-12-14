"""Windows-only synthetic MF checks. Never touches desktop pixels or audio devices."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


def run(exe, w, h, fps, ticks, samples, tone=True):
    with tempfile.TemporaryDirectory(prefix="saicord-vfr-") as folder:
        d = Path(folder)
        log, file = d / "encoder.log", d / "synthetic.mp4"
        cmd = [
            str(exe), "--test", "encode", str(w), str(h), str(fps), str(ticks // fps + 1),
            str(file), "--no-hw", "--live-bitrate", f"--ticks={ticks}", f"--samples={samples}",
        ]
        if tone:
            cmd.append("tone")
        subprocess.run(
            cmd,
            cwd=d,
            env=dict(os.environ, SAICORD_LOG=str(log), APPDATA=folder, LOCALAPPDATA=folder),
            check=True, timeout=ticks / fps + 12,
        )
        report = log.read_text(encoding="utf-8")
        assert file.is_file(), report
        sent = int(re.search(r"encode done: .*? frames=(\d+)", report).group(1))
        still = int(re.search(r"静帧续写=(\d+)", report).group(1))
        streams = json.loads(subprocess.check_output([
            "ffprobe", "-v", "error", "-show_streams", "-of", "json", str(file)
        ]))["streams"]
        v = streams[0]
        assert (v["width"], v["height"]) == (w, h)
        assert len(streams) == 1 + int(tone)
        assert abs(float(v["duration"]) - ticks / fps) < 0.002
        if tone:
            assert streams[1]["codec_name"] == "aac"
            assert abs(float(streams[1]["duration"]) - ticks / fps) < 0.03
        pts = sorted(float(x) for x in subprocess.check_output([
            "ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
            "packet=pts_time", "-of", "csv=p=0", str(file)
        ]).decode().splitlines())
        # 解码画面下缘的 16 位条码，校验画面顺序与内容时刻，不只看容器 fps。
        codes = subprocess.check_output([
            "ffmpeg", "-v", "error", "-threads", "1", "-filter_threads", "1",
            "-i", str(file), "-an", "-vf", "crop=256:16:0:ih-16,scale=16:1:flags=area,format=gray",
            "-fps_mode", "passthrough", "-pix_fmt", "gray", "-f", "rawvideo", "-"
        ])
        ids = [sum((p > 128) << i for i, p in enumerate(codes[j:j+16]))
               for j in range(0, len(codes), 16)]
        assert len(ids) == len(pts) == sent + still, report
        assert len(set(ids)) == sent and ids[0] == 0
        assert all(a < b for a, b in zip(pts, pts[1:]))
        if samples > 1:
            assert still == 0
            assert all(a < b for a, b in zip(ids, ids[1:]))
            assert max(abs(i / fps - t) for i, t in zip(ids, pts)) < 0.0001
        if samples < ticks:
            assert sent == samples
        print(f"{w}x{h} @{fps} target, {sent} real + {still} held frames, "
              f"duration={v['duration']}s, audio={tone}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    exe = args.exe.resolve(strict=True)
    run(exe, 640, 360, 30, 480, 1)
    run(exe, 1280, 720, 60, 60, 60, False)
    run(exe, 1920, 1080, 120, 240, 240)
    run(exe, 2550, 1758, 120, 1485, 40)
    run(exe, 2550, 1758, 120, 240, 240)
    run(exe, 3840, 2160, 60, 60, 60)
