"""Package the Windows app files and pin their compatible installer runtime."""
import hashlib
import json
from zipfile import ZIP_DEFLATED, ZipFile

from desktop_app_updates import EXE
from desktop_updates import INSTALLER, MANIFEST

PACKAGE = "court-monitor-app-windows-amd64.zip"
RUNTIME_SOURCES = (
    "desktop_web.py", "desktop_app_updates.py", "desktop_runtime.py", "desktop_updates.py",
    "server/store.py", "server/case_identity.py", "server/domain.py", "server/config.py",
    "server/google_oauth.py", "court_client.py", "requirements-desktop.txt", "requirements.txt",
    "build_windows.py", "installer/windows.iss", "scripts/package_windows_update.py",
    "nas/Cargo.toml", "nas/Cargo.lock", "nas/rust-toolchain.toml",
)


def runtime_id(root, libraries, model, logo):
    digest = hashlib.sha256()
    files = [(name, root / name) for name in RUNTIME_SOURCES]
    files += [("bundled/" + path.name, path) for path in [*libraries, model, logo]]
    for name, path in sorted(files):
        with path.open("rb") as stream:
            digest.update(name.encode("utf-8") + b"\0" + hashlib.file_digest(stream, "sha256").digest())
    return digest.hexdigest()


def package(root, backend, version, runtime):
    dist = root / "dist"
    dist.mkdir(exist_ok=True)
    archive = dist / PACKAGE
    with ZipFile(archive, "w", ZIP_DEFLATED, compresslevel=6) as zip_file:
        zip_file.write(backend, EXE.as_posix())
        for path in sorted((root / "server/static").iterdir()):
            if path.is_file() and path.suffix in {".html", ".css", ".js"}:
                zip_file.write(path, path.relative_to(root).as_posix())
    with archive.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    (dist / MANIFEST).write_text(json.dumps({
        "version": version, "installer": INSTALLER, "package": PACKAGE,
        "runtime": runtime, "sha256": digest,
    }) + "\n", encoding="utf-8")
