"""Build the native Windows app; compile installer/windows.iss with Inno Setup next."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import ddddocr
import onnxruntime
import PyInstaller.__main__
from PIL import Image
from desktop_app_updates import RUNTIME_FILE
from scripts.package_windows_update import package, runtime_id
from desktop_updates import VERSION_FILE, installed_version, version_parts


def visual_cpp_runtime():
    vswhere = Path(os.environ["ProgramFiles(x86)"]) / "Microsoft Visual Studio/Installer/vswhere.exe"
    install = subprocess.check_output([str(vswhere), "-latest", "-products", "*",
        "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property",
        "installationPath"], text=True).strip()
    redist = Path(install) / "VC/Redist/MSVC"
    for version in sorted(redist.glob("[0-9]*"), key=lambda p: tuple(map(int, p.name.split("."))), reverse=True):
        for folder in (version / "x64").glob("Microsoft.VC*.CRT"):
            libraries = sorted(folder.glob("*.dll"))
            if libraries:
                return libraries
    raise RuntimeError("The Visual C++ x64 redistributable files are missing from Build Tools.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--version", default=installed_version())
    args = parser.parse_args()
    version_parts(args.version)
    root = Path(__file__).resolve().parent
    assets = root / "build/desktop-assets"
    assets.mkdir(parents=True, exist_ok=True)
    icon = assets / "court-monitor.ico"
    logo = root / "docs/assets/court-monitor-icon.png"
    with Image.open(logo) as image:
        image.save(icon, sizes=[(16,16), (24,24), (32,32), (48,48), (64,64)])
    model = Path(ddddocr.__file__).parent / "common_old.onnx"
    runtime = Path(onnxruntime.__file__).parent / "capi"
    # A new staging directory avoids OneDrive locks when replacing build folders.
    with tempfile.TemporaryDirectory(prefix="court-monitor-build-") as staging:
        target = root / "nas/target"
        subprocess.run(["cargo", "build", "--release", "--locked", "--bin", "court-monitor-windows",
            "--target-dir", str(target)], cwd=root / "nas", check=True)
        version_file = Path(staging) / VERSION_FILE
        version_file.write_text(args.version + "\n", encoding="utf-8")
        backend = target / "release/court-monitor-windows.exe"
        libraries = [runtime / "onnxruntime.dll", *runtime.glob("onnxruntime_providers*.dll"), *visual_cpp_runtime()]
        runtime = runtime_id(root, libraries, model, logo)
        runtime_file = Path(staging) / RUNTIME_FILE
        runtime_file.write_text(runtime + "\n", encoding="ascii")
        package(root, backend, args.version, runtime)
        PyInstaller.__main__.run([
            "--noconfirm", "--onedir", "--windowed", "--name", "CourtMonitorPC", "--distpath", staging,
            "--icon", str(icon), "--copy-metadata", "ddddocr", "--copy-metadata", "google-auth-oauthlib",
            "--collect-data", "tzdata", "--hidden-import", "pystray._win32",
            "--add-data", f"{root / 'server/static'};server/static",
            "--add-data", f"{logo};.",
            "--add-data", f"{backend};runtime", "--add-data", f"{model};runtime",
            *(flag for library in libraries for flag in ("--add-data", f"{library};runtime")),
            "--add-data", f"{version_file};.", "--add-data", f"{runtime_file};.",
            "--exclude-module", "fastapi", "--exclude-module", "uvicorn", "--exclude-module", "starlette",
            "--exclude-module", "playwright", "--exclude-module", "pytest",
            str(root / "desktop_web.py"),
        ])
        shutil.copytree(Path(staging) / "CourtMonitorPC", root / "dist/CourtMonitorPC", dirs_exist_ok=True)
    print("Windows app ready: " + str(root / "dist/CourtMonitorPC/CourtMonitorPC.exe"))
