"""Load the release notes bundled with Court Monitor."""
import json
from pathlib import Path
import sys


NOTES_FILE = Path("nas/src/release-notes.json")
HISTORY_LIMIT = 5


def _version(value):
    parts = value.split(".")
    if len(parts) != 3 or not all(part.isascii() and part.isdecimal() for part in parts):
        return None
    return tuple(int(part) for part in parts)


def _entries():
    root = Path(getattr(sys, "_MEIPASS", Path(__file__).resolve().parent))
    return json.loads((root / NOTES_FILE).read_text(encoding="utf-8"))


def recent_release_notes(installed=None):
    ceiling = _version(installed) if installed else None
    return [entry for entry in _entries()
            if ceiling is None or _version(entry["version"]) <= ceiling][:HISTORY_LIMIT]


def github_release_notes(version):
    entries = recent_release_notes(version)
    if not entries or entries[0]["version"] != version:
        return ""
    lines = ["## 주요 변경 사항", ""]
    lines.extend(f"- {change}" for change in entries[0]["changes"])
    if len(entries) > 1:
        lines.extend(("", "<details>", "<summary>이전 버전 변경 내역</summary>", ""))
        for entry in entries[1:]:
            previous = entry["version"]
            lines.extend((f"### v{previous}", ""))
            lines.extend(f"- {change}" for change in entry["changes"])
            lines.append("")
        lines.extend(("</details>", ""))
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    print(github_release_notes(sys.argv[1]), end="")
