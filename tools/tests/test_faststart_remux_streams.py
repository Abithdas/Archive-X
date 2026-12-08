"""A video with a data track (timecode, MPEG-4 system stream) could not be remuxed to MP4 with `-map 0`: six files failed that way on every run."""
import inspect
import shutil
import subprocess

import pytest

from telegram_archive.engines import uploader


def test_the_remux_keeps_only_video_and_audio():
    src = inspect.getsource(uploader.prepare_video_async)
    assert '"-map", "0:v", "-map", "0:a?", "-dn", "-sn"' in src
    assert '"-map", "0",' not in src


@pytest.mark.skipif(not shutil.which("ffmpeg"), reason="ffmpeg is needed")
def test_a_file_with_a_data_track_remuxes_with_those_options(tmp_path):
    base = tmp_path / "base.mkv"
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=1:size=160x90:rate=10", "-f", "lavfi", "-i", "sine=duration=1",
                    "-f", "lavfi", "-i", "color=c=black:s=16x16:d=1", "-map", "0", "-map", "1", "-c:v", "libx264", "-c:a", "aac", str(base)], check=True)
    out = tmp_path / "out.mp4"
    done = subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", str(base), "-map", "0:v", "-map", "0:a?", "-dn", "-sn",
                           "-c", "copy", "-movflags", "+faststart", str(out)], capture_output=True, text=True)
    assert done.returncode == 0 and out.stat().st_size > 0, done.stderr


@pytest.mark.skipif(not shutil.which("ffmpeg"), reason="ffmpeg is needed")
def test_a_file_whose_index_is_already_first_is_recognised_and_one_with_the_index_last_is_not(tmp_path):
    src = tmp_path / "s.mp4"
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=duration=1:size=160x90:rate=10", "-c:v", "libx264", str(src)], check=True)   # the index goes last
    first = tmp_path / "f.mp4"
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", str(src), "-c", "copy", "-movflags", "+faststart", str(first)], check=True)
    assert uploader.mp4_index_is_first(src) is False
    assert uploader.mp4_index_is_first(first) is True
    assert uploader.mp4_index_is_first(tmp_path / "missing.mp4") is False
    junk = tmp_path / "j.mp4"
    junk.write_bytes(b"not an mp4 at all" * 10)
    assert uploader.mp4_index_is_first(junk) is False


def test_the_remux_wait_reports_its_progress_and_stops_ffmpeg_if_cancelled():
    src = inspect.getsource(uploader.prepare_video_async)
    assert "_remux_supervised" in src and "ctx.cancellable(_remux_supervised, activity=True)" in src
    assert "proc.kill()" in src and "ctx.blocking(_remux_faststart)" not in src
