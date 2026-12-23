"""Regenerate the length-prefixed access units using FFmpeg's synthetic testsrc2."""
import json
from pathlib import Path
import struct
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
ENCODERS = {
    "h264": ["-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
             "-x264-params", "threads=2:bframes=0:scenecut=0", "-f", "h264"],
    "hevc": ["-c:v", "libx265", "-preset", "ultrafast", "-tune", "zerolatency",
             "-x265-params", "pools=2:frame-threads=1:bframes=0:log-level=error", "-f", "hevc"],
    "av1": ["-c:v", "libaom-av1", "-usage", "realtime", "-cpu-used", "8",
            "-lag-in-frames", "0", "-row-mt", "1", "-threads", "4", "-f", "obu"],
}
# 10-bit (HDR10 signalling: BT.2020 primaries and matrix, PQ), 720p only:
# for checking 10-bit decoders, not for ranking codecs.
HDR10 = ["-color_primaries", "bt2020", "-color_trc", "smpte2084", "-colorspace", "bt2020nc"]
ENCODERS_10BIT = {
    "hevc10": ["-c:v", "libx265", "-preset", "ultrafast", "-tune", "zerolatency", "-profile:v", "main10",
               "-x265-params", "pools=2:frame-threads=1:bframes=0:log-level=error:"
               "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc", "-f", "hevc"],
    "av1-10": ["-c:v", "libaom-av1", "-usage", "realtime", "-cpu-used", "8",
               "-lag-in-frames", "0", "-row-mt", "1", "-threads", "4", "-f", "obu"],
}
SIZES = [(1280, 720, "yuv420p", ENCODERS, []), (1920, 1080, "yuv420p", ENCODERS, []),
         (3840, 2160, "yuv420p", ENCODERS, []), (1280, 720, "yuv420p10le", ENCODERS_10BIT, HDR10)]
with tempfile.TemporaryDirectory() as tmp:
    for width, height, pix_fmt, encoders, colour in SIZES:
        for codec, opts in encoders.items():
            raw = Path(tmp) / codec
            subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi", "-i",
                            f"testsrc2=size={width}x{height}:rate=60", "-frames:v", "12",
                            "-pix_fmt", pix_fmt, *colour, "-g", "60", "-b:v", "0", "-crf", "32",
                            *opts, str(raw)], check=True)
            packets = json.loads(subprocess.check_output(["ffprobe", "-v", "error", "-show_packets",
                                 "-show_entries", "packet=pos,size,flags", "-of", "json", str(raw)]))["packets"]
            assert len(packets) == 12 and "K" in packets[0]["flags"]
            data = raw.read_bytes()
            with (HERE / f"{height}.{codec}.au").open("wb") as out:
                units = [data[int(p["pos"]):int(p["pos"]) + int(p["size"])] for p in packets]
                # Some x265 builds leave a unit's 4-byte start code split:
                # "00 00 01" opens it and the first zero ends the unit
                # before. Hosts send 4-byte codes, so move the zero back.
                for i in range(1, len(units)):
                    if units[i].startswith(b"\0\0\x01") and units[i - 1].endswith(b"\0"):
                        units[i - 1], units[i] = units[i - 1][:-1], b"\0" + units[i]
                for unit in units:
                    out.write(struct.pack(">I", len(unit)))
                    out.write(unit)
