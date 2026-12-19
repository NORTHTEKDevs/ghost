"""Local speech-to-text for push-to-talk. Audio never leaves the machine.

Uses faster-whisper (CTranslate2) when it is installed:

    pip install faster-whisper

The model loads in the background at startup, so the first utterance does not
pay for it. Without faster-whisper the panel hides the mic button.
"""
from __future__ import annotations

import os
import tempfile
import threading


def available() -> bool:
    try:
        import faster_whisper  # noqa: F401
    except ImportError:
        return False
    return True


class Transcriber:
    def __init__(self, model: str = "base.en", device: str = "auto", compute_type: str = "default"):
        self.model_name, self.device, self.compute_type = model, device, compute_type
        self._model = None
        self._ready = threading.Event()
        self._error: Exception | None = None
        threading.Thread(target=self._load, daemon=True).start()

    def _load(self) -> None:
        try:
            from faster_whisper import WhisperModel

            self._model = WhisperModel(self.model_name, device=self.device, compute_type=self.compute_type)
        except Exception as e:  # reported on first use
            self._error = e
        finally:
            self._ready.set()

    def transcribe(self, audio: bytes, content_type: str = "audio/webm") -> str:
        self._ready.wait(timeout=120)
        if self._model is None:
            raise RuntimeError(f"speech model unavailable: {self._error}")
        suffix = {"audio/mp4": ".m4a", "audio/ogg": ".ogg", "audio/wav": ".wav"}.get(content_type.split(";")[0], ".webm")
        fd, path = tempfile.mkstemp(suffix=suffix)
        try:
            with os.fdopen(fd, "wb") as f:
                f.write(audio)
            segments, _ = self._model.transcribe(path, beam_size=1, vad_filter=True, language="en"
                                                 if self.model_name.endswith(".en") else None)
            return " ".join(s.text.strip() for s in segments).strip()
        finally:
            try:
                os.unlink(path)
            except OSError:
                pass
