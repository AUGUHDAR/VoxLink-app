# -*- coding: utf-8 -*-
"""Build isolated Rust CLI and legacy Go CLI binaries for voxlink-lab."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
from datetime import datetime
from pathlib import Path

LAB_ROOT = Path(__file__).resolve().parent.parent
APP_ROOT = LAB_ROOT.parent / "VoxLink-app"


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def build_env() -> dict[str, str]:
    env = os.environ.copy()
    if os.name == "nt":
        kits = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / "Windows Kits" / "10" / "Lib"
        candidates = sorted(kits.glob("*/um/x64"), reverse=True) if kits.exists() else []
        debuggers = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / "Windows Kits" / "10" / "Debuggers" / "lib" / "x64"
        if debuggers.exists():
            candidates.append(debuggers)
        existing = env.get("LIB", "")
        env["LIB"] = os.pathsep.join([*(str(path) for path in candidates), existing])
    env.setdefault("CARGO_INCREMENTAL", "0")
    return env


def run(command: list[str], cwd: Path, log: Path) -> None:
    with log.open("wb") as output:
        completed = subprocess.run(command, cwd=str(cwd), stdout=output,
                                   stderr=subprocess.STDOUT, env=build_env())
    if completed.returncode:
        raise RuntimeError(f"command failed ({completed.returncode}): {command}; see {log}")


def prepare_sources(target: Path) -> tuple[Path, dict]:
    """Create a build-only source snapshot; never patch the working tree."""
    source = target / "source"
    if source.exists():
        shutil.rmtree(source)
    source.mkdir(parents=True)
    manifest = target / "source-patches.json"
    if manifest.exists():
        manifest.unlink()
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copyfile(APP_ROOT / name, source / name)
    # 目录已分类：lang/frontend-mobile/crates/src-tauri 同在 app/rust/desktop/ 下，
    # 快照里保持同样相对关系，crate 用 ../../<资源> 就能命中。
    desktop = APP_ROOT / "app" / "rust" / "desktop"
    for name in ("lang", "frontend-mobile"):
        if (desktop / name).exists():
            shutil.copytree(desktop / name, source / name)
    shutil.copytree(desktop / "crates", source / "crates")
    if (desktop / "src-tauri").exists():
        shutil.copytree(desktop / "src-tauri", source / "src-tauri")
    # 旧 Go 实现已退役并收进 app/legacy-go；仅 --go-only 构建时才需要
    legacy_go = APP_ROOT / "app" / "legacy-go"
    if legacy_go.exists():
        for path in legacy_go.iterdir():
            if path.is_file() and path.suffix in (".go", ".mod", ".sum"):
                shutil.copyfile(path, source / path.name)
    patches = []

    def replace(relative: str, old: str, new: str) -> None:
        path = source / relative
        text = path.read_text(encoding="utf-8")
        if old not in text:
            raise RuntimeError(f"source patch anchor missing: {relative}")
        path.write_text(text.replace(old, new, 1), encoding="utf-8")
        patches.append({"file": relative, "old": old, "new": new})

    # Legacy Go production stays fixed; only this copied source gets a lab-only override.
    replace("app.go", '\t"net/url"\n', '\t"net/url"\n\t"os"\n')
    replace("app.go", '\tclientProtocolVersion = 7\n)',
            '\tclientProtocolVersion = 7\n)\n\n'
            '// lab-only override: production sources and normal builds do not use this.\n'
            'func labServerURL() string {\n'
            '    if value := strings.TrimSpace(os.Getenv("VOXLINK_LAB_SERVER_URL")); value != "" {\n'
            '        return strings.TrimRight(value, "/")\n'
            '    }\n'
            '    return defaultServerURL\n'
            '}')
    replace("settings.go", "\ts.ServerURL = defaultServerURL",
            "\ts.ServerURL = labServerURL()")
    manifest.write_text(json.dumps({"source": str(source), "patches": patches},
                                   ensure_ascii=False, indent=2), encoding="utf-8")
    workspace = source / "Cargo.toml"
    text = workspace.read_text(encoding="utf-8")
    # 拷贝到 source/ 后 workspace 成员用的是扁平化路径
    text = text.replace(
        'members = ["app/rust/desktop/crates/voxlink-core", "app/rust/desktop/crates/voxlink-cli", "app/rust/desktop/src-tauri"]',
        'members = ["crates/voxlink-core", "crates/voxlink-cli"]')
    workspace.write_text(text, encoding="utf-8")
    return source, {"patches": patches}


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-only", action="store_true")
    parser.add_argument("--go-only", action="store_true")
    parser.add_argument("--target-dir", type=Path, default=LAB_ROOT / "build")
    args = parser.parse_args(argv)
    args.target_dir.mkdir(parents=True, exist_ok=True)
    outputs = {}
    rust_errors = []
    if not args.go_only:
        source, patch_record = prepare_sources(args.target_dir)
        cargo_target = args.target_dir / "cargo"
        try:
            run(["cargo", "build", "-p", "voxlink-cli", "--features", "lab-server-url",
                 "--target-dir", str(cargo_target)], source, args.target_dir / "rust-build.log")
            binary = cargo_target / "debug" / "voxlink.exe"
            shutil.copyfile(binary, args.target_dir / "voxlink-rust-lab.exe")
            outputs["rust"] = args.target_dir / "voxlink-rust-lab.exe"
        except RuntimeError as exc:
            rust_errors.append(str(exc))
    source = APP_ROOT
    if not args.rust_only:
        source, _ = prepare_sources(args.target_dir)
        try:
            run(["go", "build", "-tags", "cli", "-o", str(args.target_dir / "voxlink-go-cli.exe"), "."],
                source, args.target_dir / "go-build.log")
            outputs["go"] = args.target_dir / "voxlink-go-cli.exe"
        except RuntimeError as exc:
            rust_errors.append(str(exc))
    manifest = {
        "builtAt": datetime.now().isoformat(),
        "note": "Build-only source snapshot applies the recorded lab server override; production sources are untouched.",
        "errors": rust_errors,
        "artifacts": {name: {"path": str(path), "sha256": sha256(path),
                             "bytes": path.stat().st_size} for name, path in outputs.items()},
    }
    (args.target_dir / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(manifest, ensure_ascii=False, indent=2))
    return 1 if rust_errors else 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:  # noqa: BLE001
        print(f"build failed: {exc}", file=sys.stderr)
        raise SystemExit(1)
