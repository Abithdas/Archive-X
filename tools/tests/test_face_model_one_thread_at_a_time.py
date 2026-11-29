"""The face detector is shared by the metadata scan's worker threads; two threads inside it crashed the whole application (heap corruption). Only one may be inside at a time."""
import threading
import time

import numpy as np

from telegram_archive.engines import photo_face_clustering as pfc


class Detector:
    def __init__(self):
        self.inside = 0
        self.max_inside = 0
        self.guard = threading.Lock()

    def setInputSize(self, size):
        pass

    def detect(self, image):
        with self.guard:
            self.inside += 1
            self.max_inside = max(self.max_inside, self.inside)
        time.sleep(0.02)
        with self.guard:
            self.inside -= 1
        return True, None


def test_threads_never_run_the_detector_together(tmp_path, monkeypatch):
    from PIL import Image
    path = tmp_path / "a.jpg"
    Image.fromarray(np.zeros((64, 64, 3), dtype=np.uint8)).save(path)
    det = Detector()
    errors = []

    def work():
        try:
            for _ in range(5):
                pfc._extract_faces(str(path), str(tmp_path / "crops"), det, object())
        except Exception as exc:     # noqa: BLE001
            errors.append(exc)

    threads = [threading.Thread(target=work) for _ in range(6)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    assert not errors
    assert det.max_inside == 1
