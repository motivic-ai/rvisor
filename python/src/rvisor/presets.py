"""Optional, composable language presets built strictly on `ImageStage` and `CacheMount`.

These helpers add zero server-side magic: each function simply returns a standard
immutable `ImageStage` using persistent BuildKit cache and bind mounts so any
language ecosystem plugs into the same generic `rvisor-image` layer DAG.
"""

from __future__ import annotations

import shlex
from typing import Sequence

from .image_recipe import BindMount, CacheMount, ImageStage


def python_uv(
    *,
    base: str = "python:3.12-slim",
    packages: Sequence[str] = (),
    requirements: str | None = None,
    pyproject: bool = False,
    workdir: str = "/app",
    cache_id: str = "uv-cache",
) -> ImageStage:
    """Return an `ImageStage` configured with `uv` and a persistent cache mount."""
    uv_cache = CacheMount("/root/.cache/uv", id=cache_id)
    stage = (
        ImageStage(base=base)
        .workdir(workdir)
        .env(
            {
                "PYTHONDONTWRITEBYTECODE": "1",
                "PYTHONUNBUFFERED": "1",
                "UV_CACHE_DIR": "/root/.cache/uv",
                "UV_LINK_MODE": "copy",
            }
        )
        .run(
            "command -v uv >/dev/null 2>&1 || pip install --no-cache-dir uv",
            caches=[uv_cache],
        )
    )

    if requirements is not None:
        stage = stage.run(
            "uv pip install --system --requirement /tmp/rvisor-uv/requirements.txt",
            caches=[uv_cache],
            binds=[BindMount("/tmp/rvisor-uv/requirements.txt", source=requirements)],
        )

    if pyproject:
        stage = stage.run(
            "uv pip install --system --requirement /tmp/rvisor-uv/pyproject.toml",
            caches=[uv_cache],
            binds=[BindMount("/tmp/rvisor-uv/pyproject.toml", source="pyproject.toml")],
        )

    if packages:
        quoted = " ".join(shlex.quote(pkg) for pkg in packages)
        stage = stage.run(
            f"uv pip install --system {quoted}",
            caches=[uv_cache],
        )

    return stage


def node_bun(
    *,
    base: str = "oven/bun:1-slim",
    packages: Sequence[str] = (),
    lockfile: bool = True,
    build_cmd: str | None = None,
    workdir: str = "/app",
    cache_id: str = "bun-cache",
) -> ImageStage:
    """Return an `ImageStage` configured with `bun` and a persistent cache mount."""
    bun_cache = CacheMount("/root/.bun/install/cache", id=cache_id)
    stage = (
        ImageStage(base=base)
        .workdir(workdir)
        .env("BUN_INSTALL_CACHE_DIR", "/root/.bun/install/cache")
    )

    if packages:
        quoted = " ".join(shlex.quote(pkg) for pkg in packages)
        stage = stage.run(
            f"bun add {quoted}",
            caches=[bun_cache],
        )
    elif lockfile:
        stage = stage.copy(["package.json", "bun.lock"], f"{workdir.rstrip('/')}/").run(
            "bun install --frozen-lockfile",
            caches=[bun_cache],
        )
    else:
        stage = stage.copy("package.json", f"{workdir.rstrip('/')}/").run(
            "bun install",
            caches=[bun_cache],
        )

    if build_cmd is not None:
        stage = stage.run(build_cmd, caches=[bun_cache])

    return stage


def rust(
    *,
    base: str = "rust:1.85-slim",
    features: Sequence[str] = (),
    release: bool = True,
    binary: str | None = None,
    workdir: str = "/src",
    cache_prefix: str = "cargo",
) -> ImageStage:
    """Return an `ImageStage` configured with Cargo registry, git, and locked target caches."""
    clean_workdir = workdir.rstrip("/") or "/"
    target_cache_path = "/target" if clean_workdir == "/" else f"{clean_workdir}/target"
    caches = [
        CacheMount("/usr/local/cargo/registry", id=f"{cache_prefix}-registry"),
        CacheMount("/usr/local/cargo/git", id=f"{cache_prefix}-git"),
        CacheMount(target_cache_path, id=f"{cache_prefix}-target", sharing="locked"),
    ]

    cmd_parts = ["cargo", "build"]
    if release:
        cmd_parts.append("--release")
    if features:
        cmd_parts.extend(["--features", shlex.quote(",".join(features))])
    if binary is not None:
        cmd_parts.extend(["--bin", shlex.quote(binary)])

    profile_dir = "release" if release else "debug"
    build_cmd = " ".join(cmd_parts)
    if binary is not None:
        quoted_bin = shlex.quote(binary)
        export_cmd = (
            f"mkdir -p /out && cp {shlex.quote(target_cache_path)}/{profile_dir}/{quoted_bin} /out/{quoted_bin}"
        )
    else:
        export_cmd = (
            f"mkdir -p /out && find {shlex.quote(target_cache_path)}/{profile_dir} "
            "-maxdepth 1 -type f -executable -exec cp {} /out/ +"
        )

    return (
        ImageStage(base=base)
        .workdir(workdir)
        .env("CARGO_TERM_COLOR", "always")
        .copy(".", ".")
        .run(f"{build_cmd} && {export_cmd}", caches=caches)
    )


__all__ = [
    "node_bun",
    "python_uv",
    "rust",
]
