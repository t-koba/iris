"""Checks runtime attribution from Iris's exact-library smoke gate."""

from pathlib import Path

RUNTIME_ENV = "IRIS_PDFIUM_REQUIRE_LIBRARY"
MAX_RUNTIME_PATH_CHARS = 4096


def require_runtime(record, library):
    if record.get("required") is not True:
        raise ValueError("PREVIEW_PDFIUM_RUNTIME record did not require the staged library")
    path = record.get("path")
    if not isinstance(path, str) or not 0 < len(path) <= MAX_RUNTIME_PATH_CHARS:
        raise ValueError("PREVIEW_PDFIUM_RUNTIME record has no bounded library path")
    if not Path(path).is_absolute():
        raise ValueError("PDFium runtime path is not absolute")
    try:
        matches = Path(path).resolve(strict=True) == library.resolve(strict=True)
    except OSError as exc:
        raise ValueError("PDFium runtime library is not the staged candidate") from exc
    if not matches:
        raise ValueError("PDFium runtime library is not the staged candidate")
