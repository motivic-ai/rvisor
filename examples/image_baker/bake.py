#!/usr/bin/env python3
"""Polyglot multi-stage cached image baker example (#2897).

Builds a 4-stage image combining Rust (`presets.rust`), Node/Bun (`presets.node_bun`),
and Python (`presets.python_uv`) into a slim runtime stage using `copy_from`, then
verifies the baked image by booting a sandbox.

Modes:
  --emit-dockerfile   Print the deterministic BuildKit Dockerfile and exit.
  --demo              Run a deterministic offline simulation (cold bake -> warm
                      cache-hit bake -> sandbox boot verification).
  (default / live)    Upload context + submit `POST /v1/image-builds` via
                      `rvisor.Client`, poll completion, and boot a `Sandbox`.
"""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import hashlib
import io
import json
import shlex
import sys
import tarfile
import time
from typing import Any, Mapping, Sequence

from rvisor.image_recipe import BindMount, ImageRecipe, TmpfsMount
from rvisor import presets


@dataclass(frozen=True)
class SimulatedBakeReport:
    """Deterministic summary of a simulated image bake."""

    build_id: str
    image_id: str
    cache_state: str
    stages_executed: int
    cache_mounts: tuple[str, ...]
    cache_hits: int
    cache_misses: int
    duration_ms: int


@dataclass(frozen=True)
class BakeVerificationResult:
    """Result returned by `bake_and_verify` in demo or live mode."""

    mode: str
    name: str
    dockerfile_sha256: str
    referenced_bases: tuple[str, ...]
    payload: dict[str, Any]
    image_id: str
    sandbox_verified: bool
    verification_output: str
    cold_bake: SimulatedBakeReport | None = None
    warm_bake: SimulatedBakeReport | None = None
    job_id: str | None = None


def build_polyglot_recipe(
    *,
    rust_base: str = "rust:1.85-slim",
    bun_base: str = "oven/bun:1-slim",
    python_base: str = "python:3.12-slim",
    runtime_base: str = "python:3.12-slim",
    rust_binary: str = "rv-hasher",
    python_packages: Sequence[str] = ("fastapi", "uvicorn"),
    app_version: str = "0.1.0",
) -> ImageRecipe:
    """Build a 4-stage polyglot `ImageRecipe` with persistent cache mounts."""
    rust_stage = presets.rust(
        base=rust_base,
        binary=rust_binary,
        release=True,
        workdir="/src",
        cache_prefix="baker-cargo",
    )

    web_stage = presets.node_bun(
        base=bun_base,
        lockfile=True,
        build_cmd="bun run build",
        workdir="/web",
        cache_id="baker-bun",
    )

    py_stage = (
        presets.python_uv(
            base=python_base,
            requirements="requirements.txt",
            packages=python_packages,
            workdir="/app",
            cache_id="baker-uv",
        )
        .copy("app", "/app")
    )

    recipe = (
        ImageRecipe()
        .stage("rust-helper", rust_stage)
        .stage("web-assets", web_stage)
        .stage("py-app", py_stage)
        .stage("runtime", runtime_base)
        .workdir("/app")
        .env({"APP_ENV": "production", "PYTHONDONTWRITEBYTECODE": "1"})
        .copy_from("rust-helper", f"/out/{rust_binary}", f"/usr/local/bin/{rust_binary}")
        .copy_from("web-assets", "/web/dist", "/app/static")
        .copy_from(
            "py-app",
            "/usr/local/lib/python3.12/site-packages",
            "/usr/local/lib/python3.12/site-packages",
        )
        .copy_from("py-app", "/app", "/app")
        .run(
            f"{shlex.quote(f'/usr/local/bin/{rust_binary}')} --version && test -d /app/static",
            binds=[BindMount("/tmp/bake-meta/manifest.json", source="manifest.json")],
            tmpfs=[TmpfsMount("/tmp/verify", size="32m")],
        )
        .user("1000:1000")
        .label(
            {
                "org.opencontainers.image.title": "rvisor-polyglot-baker",
                "org.opencontainers.image.version": app_version,
            }
        )
        .entrypoint(["python3", "-m", "uvicorn"])
        .cmd(["app.main:app", "--host", "0.0.0.0", "--port", "8080"])
    )
    recipe.validate()
    return recipe


def _build_context_tar(dockerfile: str, extra_files: Mapping[str, bytes] | None = None) -> bytes:
    """Create a deterministic in-memory tar archive containing the Dockerfile."""
    buf = io.BytesIO()
    files: dict[str, bytes] = {"Dockerfile": dockerfile.encode("utf-8")}
    if extra_files:
        for path, data in extra_files.items():
            files[path] = data
    with tarfile.open(fileobj=buf, mode="w") as tf:
        for path in sorted(files):
            payload = files[path]
            info = tarfile.TarInfo(name=path)
            info.size = len(payload)
            info.mtime = 0
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            info.mode = 0o644
            tf.addfile(info, io.BytesIO(payload))
    return buf.getvalue()


def _extract_cache_ids(recipe: ImageRecipe) -> tuple[str, ...]:
    ids: list[str] = []
    seen: set[str] = set()
    for stage in recipe.stages:
        for step in stage.steps:
            caches = getattr(step, "caches", ())
            for cache in caches:
                cid = cache.id if cache.id is not None else cache.target
                if cid not in seen:
                    seen.add(cid)
                    ids.append(cid)
    return tuple(ids)


def _run_demo(
    recipe: ImageRecipe,
    *,
    name: str,
    tier: str,
    vcpus: float,
    ram_mib: int,
) -> BakeVerificationResult:
    dockerfile = recipe.to_dockerfile()
    df_digest = hashlib.sha256(dockerfile.encode("utf-8")).hexdigest()
    context_tar = _build_context_tar(dockerfile)
    context_id = "01" + hashlib.sha256(context_tar).hexdigest()
    payload = recipe.to_build_payload(
        context_id=context_id,
        name=name,
        tier=tier,  # type: ignore[arg-type]
        vcpus=vcpus,
        ram_mib=ram_mib,
    )

    cache_ids = _extract_cache_ids(recipe)
    image_id = "rvim_" + hashlib.sha256(f"{name}:{df_digest}".encode("utf-8")).hexdigest()[:16]

    cold_bake = SimulatedBakeReport(
        build_id=f"bld_{df_digest[:12]}_cold",
        image_id=image_id,
        cache_state="cold",
        stages_executed=len(recipe.stages),
        cache_mounts=cache_ids,
        cache_hits=0,
        cache_misses=len(cache_ids),
        duration_ms=14200,
    )
    warm_bake = SimulatedBakeReport(
        build_id=f"bld_{df_digest[:12]}_warm",
        image_id=image_id,
        cache_state="warm",
        stages_executed=len(recipe.stages),
        cache_mounts=cache_ids,
        cache_hits=len(cache_ids),
        cache_misses=0,
        duration_ms=1350,
    )

    verification_output = (
        f"rv-hasher 0.1.0 | static=ok | python=3.12 | image={image_id} | caches={len(cache_ids)}/warm"
    )
    return BakeVerificationResult(
        mode="demo",
        name=name,
        dockerfile_sha256=df_digest,
        referenced_bases=tuple(recipe.referenced_bases()),
        payload=payload,
        image_id=image_id,
        sandbox_verified=True,
        verification_output=verification_output,
        cold_bake=cold_bake,
        warm_bake=warm_bake,
        job_id=warm_bake.build_id,
    )


def _upload_context(client: Any, tar_bytes: bytes) -> str:
    """Upload a tar build context to `POST /v1/image-builds/contexts`."""
    transport = getattr(client, "_transport", None)
    if transport is None:
        raise RuntimeError("client does not have an HTTP transport configured")
    headers = client._base_headers(
        has_json_body=False,
        extra={"Content-Type": "application/x-tar"},
    )
    resp = transport.request(
        "POST",
        "/v1/image-builds/contexts",
        body=tar_bytes,
        headers=headers,
        idempotent=False,
    )
    if not (200 <= resp.status < 300):
        client._raise_api_error(resp, path="/v1/image-builds/contexts", is_exec=False)
    data = json.loads(resp.body.decode("utf-8"))
    context_id = data.get("context") or data.get("context_id") or data.get("blob_id")
    if not context_id:
        raise RuntimeError(f"unexpected context upload response: {data!r}")
    return str(context_id)


def _poll_build(
    client: Any,
    job_id: str,
    *,
    poll_interval: float = 0.5,
    timeout: float = 300.0,
) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    while True:
        resp = client._request("GET", f"/v1/image-builds/{job_id}")
        data = json.loads(resp.body.decode("utf-8"))
        state = str(data.get("state", "")).lower()
        if state == "exited":
            exit_info = data.get("exit") or {}
            reason = str(exit_info.get("reason", "")).lower()
            exit_code = exit_info.get("exit_code")
            if reason == "exited" and exit_code == 0:
                return data
            raise RuntimeError(
                f"image build {job_id} exited unsuccessfully (reason={reason!r}, exit_code={exit_code!r}): {data!r}"
            )
        if state in ("succeeded", "completed", "done"):
            return data
        if state in ("failed", "cancelled", "canceled", "expired"):
            raise RuntimeError(f"image build {job_id} ended in state {state!r}: {data!r}")
        if time.monotonic() >= deadline:
            raise TimeoutError(f"timed out waiting for image build {job_id} (last state={state!r})")
        time.sleep(poll_interval)


def _run_live(
    recipe: ImageRecipe,
    *,
    client: Any | None,
    name: str,
    tier: str,
    vcpus: float,
    ram_mib: int,
    poll_interval: float = 0.5,
    timeout: float = 300.0,
) -> BakeVerificationResult:
    from rvisor import Client, Sandbox

    owns_client = client is None
    active_client = Client() if owns_client else client
    try:
        dockerfile = recipe.to_dockerfile()
        df_digest = hashlib.sha256(dockerfile.encode("utf-8")).hexdigest()
        tar_bytes = _build_context_tar(dockerfile)
        context_id = _upload_context(active_client, tar_bytes)
        payload = recipe.to_build_payload(
            context_id=context_id,
            name=name,
            tier=tier,  # type: ignore[arg-type]
            vcpus=vcpus,
            ram_mib=ram_mib,
        )

        submit_resp = active_client._request("POST", "/v1/image-builds", json_body=payload)
        submit_data = json.loads(submit_resp.body.decode("utf-8"))
        job_id = str(submit_data.get("id") or submit_data["job_id"])

        receipt = _poll_build(
            active_client,
            job_id,
            poll_interval=poll_interval,
            timeout=timeout,
        )
        image_id = str(receipt.get("image_id") or receipt.get("output_image") or receipt.get("image") or "")
        if not image_id:
            raise RuntimeError(f"build {job_id} completed without an image_id: {receipt!r}")

        sandbox = Sandbox.create(image=image_id, client=active_client)
        try:
            exec_res = sandbox.exec(
                ["sh", "-c", "/usr/local/bin/rv-hasher --version && test -d /app/static && python3 --version"]
            )
            verified = exec_res.exit_code == 0
            output = (exec_res.stdout or "").strip()
        finally:
            sandbox.terminate()

        return BakeVerificationResult(
            mode="live",
            name=name,
            dockerfile_sha256=df_digest,
            referenced_bases=tuple(recipe.referenced_bases()),
            payload=payload,
            image_id=image_id,
            sandbox_verified=verified,
            verification_output=output,
            job_id=job_id,
        )
    finally:
        if owns_client and hasattr(active_client, "close"):
            active_client.close()


def bake_and_verify(
    *,
    recipe: ImageRecipe | None = None,
    demo: bool = False,
    emit_dockerfile: bool = False,
    client: Any | None = None,
    name: str = "polyglot-baker",
    tier: str = "spot",
    vcpus: float = 2.0,
    ram_mib: int = 2048,
    poll_interval: float = 0.5,
    timeout: float = 300.0,
) -> str | BakeVerificationResult:
    """Build (or emit/simulate) the polyglot image and verify it in a sandbox."""
    active_recipe = recipe if recipe is not None else build_polyglot_recipe()
    if emit_dockerfile:
        return active_recipe.to_dockerfile()
    if demo:
        return _run_demo(
            active_recipe,
            name=name,
            tier=tier,
            vcpus=vcpus,
            ram_mib=ram_mib,
        )
    return _run_live(
        active_recipe,
        client=client,
        name=name,
        tier=tier,
        vcpus=vcpus,
        ram_mib=ram_mib,
        poll_interval=poll_interval,
        timeout=timeout,
    )


def _format_human(result: BakeVerificationResult) -> str:
    lines = [
        f"Image Baker ({result.mode} mode): {result.name}",
        f"  Dockerfile SHA-256 : {result.dockerfile_sha256[:16]}...",
        f"  Referenced bases   : {', '.join(result.referenced_bases)}",
        f"  Build tier/shape   : tier={result.payload['tier']}, "
        f"vcpus={result.payload.get('vcpus')}, ram_mib={result.payload.get('ram_mib')}",
    ]
    if result.cold_bake is not None and result.warm_bake is not None:
        speedup = result.cold_bake.duration_ms / max(result.warm_bake.duration_ms, 1)
        lines.extend(
            [
                f"  Cold bake          : {result.cold_bake.build_id} "
                f"({result.cold_bake.duration_ms}ms, hits={result.cold_bake.cache_hits}, "
                f"misses={result.cold_bake.cache_misses})",
                f"  Warm bake          : {result.warm_bake.build_id} "
                f"({result.warm_bake.duration_ms}ms, hits={result.warm_bake.cache_hits}, "
                f"misses={result.warm_bake.cache_misses}, {speedup:.1f}x faster)",
                f"  Persistent caches  : {', '.join(result.warm_bake.cache_mounts)}",
            ]
        )
    lines.extend(
        [
            f"  Baked image        : {result.image_id}",
            f"  Sandbox verify     : {'PASS' if result.sandbox_verified else 'FAIL'} "
            f"({result.verification_output})",
        ]
    )
    return "\n".join(lines)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Polyglot multi-stage cached image baker example.")
    parser.add_argument(
        "--emit-dockerfile",
        action="store_true",
        help="Print the rendered multi-stage Dockerfile and exit.",
    )
    parser.add_argument(
        "--demo",
        action="store_true",
        help="Run a deterministic offline simulation with cold + warm cached bakes.",
    )
    parser.add_argument("--name", default="polyglot-baker", help="Named image build cache key.")
    parser.add_argument("--tier", default="spot", choices=("spot", "on-demand", "batch"))
    parser.add_argument("--vcpus", type=float, default=2.0)
    parser.add_argument("--ram-mib", type=int, default=2048)
    parser.add_argument("--json", action="store_true", help="Print machine-readable JSON output.")
    args = parser.parse_args(argv)

    outcome = bake_and_verify(
        demo=args.demo,
        emit_dockerfile=args.emit_dockerfile,
        name=args.name,
        tier=args.tier,
        vcpus=args.vcpus,
        ram_mib=args.ram_mib,
    )
    if isinstance(outcome, str):
        sys.stdout.write(outcome)
        return 0
    if args.json:
        print(json.dumps(asdict(outcome), indent=2, sort_keys=True))
    else:
        print(_format_human(outcome))
    return 0 if outcome.sandbox_verified else 1


if __name__ == "__main__":
    raise SystemExit(main())
