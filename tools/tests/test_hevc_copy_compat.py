"""HEVC video is copied (not re-encoded) when the player says this web view decodes it; only the audio is converted."""
from telegram_archive.playback import media_tools as mt

INFO = {"vcodec": "hevc", "pix_fmt": "yuv420p10le", "acodec": "eac3", "height": 1080, "fps": 24}


def test_hevc_is_converted_by_default():
    assert mt.plan_compat(INFO)["copy_video"] is False


def test_hevc_is_copied_when_the_browser_decodes_it():
    plan = mt.plan_compat(INFO, hevc_copy=True)
    assert plan["copy_video"] is True and plan["copy_audio"] is False


def test_other_pixel_formats_still_convert():
    assert mt.plan_compat({**INFO, "pix_fmt": "yuv444p"}, hevc_copy=True)["copy_video"] is False


def test_command_copies_video_tags_hvc1_and_converts_audio():
    cmd = mt.compat_command("ffmpeg", "http://x/v", INFO, 0.0, "copy", None, hevc_copy=True)
    assert cmd[cmd.index("-c:v") + 1] == "copy"
    assert cmd[cmd.index("-tag:v") + 1] == "hvc1"
    assert cmd[cmd.index("-c:a") + 1] == "aac"
    assert "libx264" not in cmd


def test_command_without_the_flag_still_encodes():
    cmd = mt.compat_command("ffmpeg", "http://x/v", INFO, 0.0, "libx264", None)
    assert "libx264" in cmd and "-tag:v" not in cmd


def test_cpu_encoder_gets_faster_presets_for_bigger_sources():
    def preset(h):
        a = mt._encoder_args("libx264", h, 24)
        return a[a.index("-preset") + 1]
    assert preset(720) == "veryfast" and preset(1080) == "superfast" and preset(2160) == "ultrafast"
