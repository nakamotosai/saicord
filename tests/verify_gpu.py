"""Run one opt-in synthetic D3D11 test and decode the output; never capture the desktop."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess as sp
import tempfile


def run(exe, mode, large):
    w, h, fps = (2324, 1506, 120) if large else (640, 360, 30)
    with tempfile.TemporaryDirectory(prefix="saicord-gpu-") as folder:
        d = Path(folder)
        log = d / "encoder.log"
        env = dict(os.environ, TMP=folder, TEMP=folder, APPDATA=folder, LOCALAPPDATA=folder,
                   SAICORD_LOG=str(log), SAICORD_TEST_LARGE="yes" if large else "no",
                   SAICORD_TEST_KEEP_GPU="yes", SAICORD_TEST_UPLOAD=mode, SAICORD_TEST_SOUND="yes")
        result = sp.check_output([
            str(exe), "rec::gpu_tests::synthetic_gpu_crop", "--exact", "--ignored",
            "--nocapture", "--test-threads=1",
        ], cwd=d, timeout=20, env=env).decode("utf-8")
        print(log.read_text(encoding="utf-8"))
        print(re.search(r"capture GPU=.*", result).group())
        ids = json.loads(re.search(r"input=(\[.*\])", result).group(1))
        assert ids and ids == sorted(set(ids)), ids
        file, = d.glob("*.mp4")
        streams = json.loads(sp.check_output([
            "ffprobe", "-v", "error", "-show_streams", "-of", "json", str(file)
        ]))["streams"]
        v, a = streams
        assert (v["width"], v["height"]) == (w, h)
        assert abs(float(v["duration"]) - 1) < 0.002 and abs(float(a["duration"]) - 1) < 0.04
        pts = sorted(float(t) for t in sp.check_output([
            "ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
            "packet=pts_time", "-of", "csv=p=0", str(file)
        ]).splitlines())
        data = sp.check_output([
            "ffmpeg", "-v", "error", "-hwaccel", "none", "-threads", "1", "-filter_threads", "1",
            "-i", str(file), "-an", "-vf", "crop=256:16:0:ih-16,scale=16:1:flags=area,format=gray",
            "-fps_mode", "passthrough", "-pix_fmt", "gray", "-f", "rawvideo", "-"
        ])
        codes = [sum((v > 128) << i for i, v in enumerate(data[j:j+16]))
                 for j in range(0, len(data), 16)]
        assert len(pts) == len(ids) and codes == ids
        assert all(abs(frame / fps - t) < 0.0001 for frame, t in zip(ids, pts))
        print(f"Verified {len(ids)}/{fps} frames ({fps - len(ids)} skipped at source), {mode}, {w}x{h}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("test_exe", type=Path)
    parser.add_argument("--mode", choices=["gpu", "cpu"], default="gpu")
    parser.add_argument("--large", action="store_true")
    args = parser.parse_args()
    run(args.test_exe.resolve(strict=True), args.mode, args.large)
