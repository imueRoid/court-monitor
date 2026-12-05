"""Select Windows application files independently of the installed runtime."""
from dataclasses import dataclass
from pathlib import Path
import re
import shutil

from desktop_updates import version_parts

RUNTIME_FILE = "windows-runtime.txt"
EXE = Path("runtime/court-monitor-windows.exe")
RESTART = 75


@dataclass(frozen=True)
class Release:
    version: str
    root: Path


class AppUpdates:
    def __init__(self, folder, installed):
        self.installed = installed
        self.root = folder / "app-updates"
        self.versions = self.root / "versions"
        self.runtime = self._read(installed.root / RUNTIME_FILE)
        if not re.fullmatch(r"[0-9a-f]{64}", self.runtime):
            self.runtime = ""

    @staticmethod
    def _read(path):
        try:
            return path.read_text(encoding="ascii").strip()
        except (FileNotFoundError, UnicodeError):
            return ""

    def release(self, marker):
        version = self._read(self.root / marker)
        try:
            if not self.runtime or version_parts(version) <= version_parts(self.installed.version):
                return None
        except ValueError:
            return None
        root = self.versions / version
        if (self._read(root / "runtime-id") != self.runtime
                or not (root / EXE).is_file() or not (root / "server/static/index.html").is_file()):
            return None
        return Release(version, root)

    def pending(self):
        candidate = self.release("pending")
        if candidate is None:
            (self.root / "pending").unlink(missing_ok=True)
        return candidate

    def _write(self, marker, version):
        temporary = self.root / (marker + ".tmp")
        temporary.write_text(version + "\n", encoding="ascii")
        temporary.replace(self.root / marker)

    def confirm(self, release):
        previous = self.release("active")
        if previous is not None and previous != release:
            self._write("previous", previous.version)
        self._write("active", release.version)
        (self.root / "pending").unlink(missing_ok=True)
        (self.root / "failed").unlink(missing_ok=True)
        keep = {item.root for item in (release, self.release("previous")) if item}
        for folder in self.versions.iterdir():
            try:
                version_parts(folder.name)
            except ValueError:
                continue
            if folder not in keep and not folder.is_symlink() and folder.is_dir():
                shutil.rmtree(folder, ignore_errors=True)

    def reject(self, release):
        self._write("failed", release.version)
        (self.root / "pending").unlink(missing_ok=True)
        if self.release("active") == release:
            previous = self.release("previous")
            if previous is None:
                (self.root / "active").unlink(missing_ok=True)
            else:
                self._write("active", previous.version)
            (self.root / "previous").unlink(missing_ok=True)
