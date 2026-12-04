"""Unit tests for ImageRecipe, typed BuildKit mounts, language presets, and examples/image_baker."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import unittest
from unittest import mock

from rvisor import presets
from rvisor.image_recipe import (
    BindMount,
    CacheMount,
    ImageRecipe,
    ImageStage,
    TmpfsMount,
)
from rvisor.transport import RawHttpResponse

REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from examples.image_baker import bake as image_baker


class MountTests(unittest.TestCase):
    def test_cache_mount_defaults_and_full_options_match_rust(self) -> None:
        default_cache = CacheMount("/root//.cache/uv/")
        self.assertEqual(
            default_cache.to_mount_flag(),
            "--mount=type=cache,id=/root/.cache/uv,target=/root/.cache/uv",
        )

        full_cache = CacheMount(
            "/usr/local/cargo/registry",
            id="cargo-reg",
            sharing="locked",
            readonly=True,
            uid=1000,
            gid=1000,
            mode="0755",
            from_stage="seed",
            source="/pre",
        )
        self.assertEqual(
            full_cache.to_mount_flag(),
            "--mount=type=cache,id=cargo-reg,target=/usr/local/cargo/registry,"
            "sharing=locked,ro,uid=1000,gid=1000,mode=0755,from=seed,source=/pre",
        )

        private_cache = CacheMount("/cache", id="pip", sharing="private", mode="700")
        self.assertEqual(
            private_cache.to_mount_flag(),
            "--mount=type=cache,id=pip,target=/cache,sharing=private,mode=0700",
        )

    def test_bind_mount_defaults_and_options_match_rust(self) -> None:
        default_bind = BindMount("/mnt/src")
        self.assertEqual(
            default_bind.to_mount_flag(),
            "--mount=type=bind,target=/mnt/src,source=/",
        )

        stage_bind = BindMount("/mnt/bin", source="/out/./bin", from_stage="builder", rw=True)
        self.assertEqual(
            stage_bind.to_mount_flag(),
            "--mount=type=bind,target=/mnt/bin,source=/out/bin,from=builder,rw",
        )

        rel_bind = BindMount("/mnt/req.txt", source="requirements.txt")
        self.assertEqual(
            rel_bind.to_mount_flag(),
            "--mount=type=bind,target=/mnt/req.txt,source=requirements.txt",
        )

    def test_tmpfs_mount_and_size_suffixes_match_rust(self) -> None:
        self.assertEqual(
            TmpfsMount("/tmp/scratch").to_mount_flag(),
            "--mount=type=tmpfs,target=/tmp/scratch",
        )
        self.assertEqual(
            TmpfsMount("/tmp/work", size="64m").to_mount_flag(),
            f"--mount=type=tmpfs,target=/tmp/work,size={64 * 1024 * 1024}",
        )
        self.assertEqual(
            TmpfsMount("/run", size="512K").to_mount_flag(),
            f"--mount=type=tmpfs,target=/run,size={512 * 1024}",
        )
        self.assertEqual(
            TmpfsMount("/run", size="2GiB").to_mount_flag(),
            f"--mount=type=tmpfs,target=/run,size={2 * 1024 * 1024 * 1024}",
        )
        self.assertEqual(
            TmpfsMount("/run", size=4096).to_mount_flag(),
            "--mount=type=tmpfs,target=/run,size=4096",
        )

    def test_mount_validation_rejects_invalid_inputs(self) -> None:
        bad_mounts = [
            CacheMount("relative/path"),
            CacheMount("/a/../b"),
            CacheMount("/cache", id="bad,id"),
            CacheMount("/cache", id="id\x07"),
            CacheMount("/cache", sharing="bogus"),  # type: ignore[arg-type]
            CacheMount("/cache", mode="0888"),
            CacheMount("/cache", mode="10000"),
            CacheMount("/cache", uid=-1),
            CacheMount("/cache", gid=-5),
            BindMount("/mnt", source="../secret"),
            BindMount("/mnt", source="app.txt,rw"),
            BindMount("/mnt/a b", source="app.txt"),
            BindMount("/mnt\nRUN id", source="app.txt"),
            TmpfsMount("relative"),
            TmpfsMount("/tmp,size=1g"),
            TmpfsMount("/tmp", size="10tb"),
            TmpfsMount("/tmp", size=""),
        ]
        for mount in bad_mounts:
            with self.subTest(mount=mount):
                with self.assertRaises(ValueError):
                    mount.to_mount_flag()


class ImageRecipeTests(unittest.TestCase):
    def test_single_stage_and_special_base_constructors(self) -> None:
        oci = ImageRecipe.from_oci("python:3.12-slim").workdir("/app").run("echo hi")
        self.assertEqual(
            oci.to_dockerfile(),
            "FROM python:3.12-slim\nWORKDIR /app\nRUN echo hi\n",
        )
        self.assertEqual(oci.referenced_bases(), ["python:3.12-slim"])

        scratch = ImageRecipe.from_scratch(stage="empty").copy("bin/app", "/app").entrypoint(["/app"])
        self.assertEqual(
            scratch.to_dockerfile(),
            'FROM scratch AS empty\nCOPY ["bin/app","/app"]\nENTRYPOINT ["/app"]\n',
        )
        self.assertEqual(scratch.referenced_bases(), [])

        named = ImageRecipe.from_named_image("ubuntu-24.04", stage="base").run("true")
        self.assertIn("FROM rvisor-image://ubuntu-24.04 AS base\n", named.to_dockerfile())
        self.assertEqual(named.referenced_bases(), ["rvisor-image://ubuntu-24.04"])

        snap_id = ImageRecipe.from_snapshot(snapshot_id="snap-abc123", stage="s1").run("true")
        self.assertIn("FROM rvisor-snap-id://snap-abc123 AS s1\n", snap_id.to_dockerfile())
        self.assertEqual(snap_id.referenced_bases(), ["rvisor-snap-id://snap-abc123"])

        snap_name = ImageRecipe.from_snapshot(snapshot_name="warm-py312", stage="s2").run("true")
        self.assertIn("FROM rvisor-snap-name://warm-py312 AS s2\n", snap_name.to_dockerfile())
        self.assertEqual(snap_name.referenced_bases(), ["rvisor-snap-name://warm-py312"])

        with self.assertRaises(ValueError):
            ImageRecipe.from_snapshot()
        with self.assertRaises(ValueError):
            ImageRecipe.from_snapshot(snapshot_id="a", snapshot_name="b")

    def test_from_dockerfile_and_referenced_bases(self) -> None:
        raw = (
            "FROM rvisor-image://ubuntu-24.04 AS base\n"
            "RUN echo hi\n"
            "FROM base AS final\n"
            "COPY --from=base /a /a\n"
        )
        recipe = ImageRecipe.from_dockerfile(raw, target="final")
        recipe.validate()
        self.assertEqual(recipe.to_dockerfile(), raw)
        self.assertEqual(recipe.referenced_bases(), ["rvisor-image://ubuntu-24.04"])

        with self.assertRaises(ValueError):
            ImageRecipe.from_dockerfile("RUN echo no-from").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_dockerfile(raw, target="missing").validate()

    def test_multi_stage_dag_immutability_and_deterministic_rendering(self) -> None:
        base_recipe = ImageRecipe.from_oci("rust:1.85-slim", stage="builder").workdir("/src")
        derived = (
            base_recipe.env("CARGO_TERM_COLOR", "always")
            .copy(["Cargo.toml", "Cargo.lock"], "/src/")
            .run(
                "cargo build --release",
                caches=[
                    CacheMount("/usr/local/cargo/registry", id="cargo-reg", sharing="locked"),
                    CacheMount("/root/.cache/uv", id="uv-cache"),
                ],
                binds=[BindMount("/src/src", source="src")],
                tmpfs=[TmpfsMount("/tmp/build", size="64m")],
                network="none",
            )
            .stage("runtime", "scratch")
            .copy_from("builder", "/src/target/release/app", "/app", chown="1000:1000")
            .user("1000:1000")
            .label("org.opencontainers.image.title", 'polyglot "demo"')
            .entrypoint(["/app"])
            .cmd(["--serve"])
        )

        # Original recipe must remain immutable.
        self.assertEqual(len(base_recipe.stages), 1)
        self.assertEqual(len(base_recipe.stages[0].steps), 1)
        self.assertEqual(len(derived.stages), 2)

        df_a = derived.to_dockerfile()
        df_b = derived.to_dockerfile()
        self.assertEqual(df_a, df_b)

        expected = (
            "FROM rust:1.85-slim AS builder\n"
            "WORKDIR /src\n"
            'ENV CARGO_TERM_COLOR="always"\n'
            'COPY ["Cargo.toml","Cargo.lock","/src/"]\n'
            "RUN --mount=type=cache,id=cargo-reg,target=/usr/local/cargo/registry,sharing=locked "
            "--mount=type=cache,id=uv-cache,target=/root/.cache/uv "
            "--mount=type=bind,target=/src/src,source=src "
            f"--mount=type=tmpfs,target=/tmp/build,size={64 * 1024 * 1024} "
            "--network=none cargo build --release\n"
            "\n"
            "FROM scratch AS runtime\n"
            'COPY --from=builder --chown=1000:1000 ["/src/target/release/app","/app"]\n'
            "USER 1000:1000\n"
            'LABEL org.opencontainers.image.title="polyglot \\"demo\\""\n'
            'ENTRYPOINT ["/app"]\n'
            'CMD ["--serve"]\n'
        )
        self.assertEqual(df_a, expected)

    def test_referenced_bases_deduplicates_and_excludes_internal_stages(self) -> None:
        recipe = (
            ImageRecipe.from_named_image("ubuntu-24.04", stage="s_named")
            .stage("s_snap_id", "rvisor-snap-id://snap-abc123")
            .stage("s_snap_name", "rvisor-snap-name://warm-py312")
            .stage("s_dup", "rvisor-image://ubuntu-24.04")
            .stage("final", "s_snap_name")
        )
        recipe.validate()
        self.assertEqual(
            recipe.referenced_bases(),
            [
                "rvisor-image://ubuntu-24.04",
                "rvisor-snap-id://snap-abc123",
                "rvisor-snap-name://warm-py312",
            ],
        )

    def test_validation_rejects_invalid_dags_and_operands(self) -> None:
        # Empty recipe.
        with self.assertRaises(ValueError):
            ImageRecipe().validate()

        # Duplicate stage names (case-insensitive).
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="Build").stage("build", "scratch").validate()

        # Self and forward stage base references.
        with self.assertRaises(ValueError):
            ImageRecipe.from_oci("loop", stage="loop").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_oci("second", stage="first").stage("second", "scratch").validate()

        # Unknown, self, and forward copy_from references.
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="a").copy_from("unknown", "/x", "/y").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="a").copy_from("a", "/x", "/y").validate()
        with self.assertRaises(ValueError):
            (
                ImageRecipe.from_scratch(stage="first")
                .copy_from("second", "/a", "/b")
                .stage("second", "scratch")
                .validate()
            )

        # Unknown and forward mount from_stage references.
        with self.assertRaises(ValueError):
            (
                ImageRecipe.from_scratch(stage="first")
                .run("ls /mnt", binds=[BindMount("/mnt", source="/out", from_stage="missing")])
                .validate()
            )
        with self.assertRaises(ValueError):
            (
                ImageRecipe.from_scratch(stage="first")
                .run("ls /mnt", binds=[BindMount("/mnt", source="/out", from_stage="second")])
                .stage("second", "scratch")
                .validate()
            )
        with self.assertRaises(ValueError):
            (
                ImageRecipe.from_scratch(stage="first")
                .run("ls /c", caches=[CacheMount("/c", from_stage="missing")])
                .validate()
            )

        # Empty RUN command, trailing backslash, leading `--`.
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="only").run("   ").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="only").run([]).validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="only").run("echo hi \\").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="only").run("--network=host id").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="only").workdir("/app\\").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="only").user("root\\  ").validate()

        # Unknown target_stage and invalid platform.
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="only").with_target("nope").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_scratch(stage="only").with_platform("linux/amd64\nRUN id").validate()

    def test_to_build_payload_canonical_schema(self) -> None:
        recipe = (
            ImageRecipe.from_oci("python:3.12-slim", stage="app")
            .workdir("/app")
            .run("echo ready")
            .with_target("app")
            .with_platform("linux/arm64/v8")
            .with_build_arg("PROFILE", "release")
        )
        ctx_id = "01" + ("ab" * 32)
        payload = recipe.to_build_payload(
            context_id=ctx_id,
            name="my-app",
            tier="spot",
            vcpus=4.0,
            ram_mib=4096,
        )
        self.assertEqual(
            payload,
            {
                "dockerfile_path": "Dockerfile",
                "tier": "spot",
                "context": ctx_id,
                "name": "my-app",
                "vcpus": 4.0,
                "ram_mib": 4096,
                "target_stage": "app",
                "build_args": {"PROFILE": "release"},
                "platform": {"os": "linux", "architecture": "arm64", "variant": "v8"},
            },
        )

        with self.assertRaises(ValueError):
            recipe.to_build_payload(tier="invalid")  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            recipe.to_build_payload(vcpus=0)
        with self.assertRaises(ValueError):
            recipe.to_build_payload(ram_mib=-128)


class PresetsTests(unittest.TestCase):
    def test_python_uv_preset(self) -> None:
        stage = presets.python_uv(
            base="python:3.12-slim",
            packages=("httpx", "pydantic>=2"),
            requirements="requirements.txt",
            pyproject=True,
            workdir="/svc",
            cache_id="svc-uv",
        )
        self.assertIsInstance(stage, ImageStage)
        df = stage.named("py").to_recipe().to_dockerfile()
        self.assertIn("FROM python:3.12-slim AS py", df)
        self.assertIn("WORKDIR /svc", df)
        self.assertIn("--mount=type=cache,id=svc-uv,target=/root/.cache/uv", df)
        self.assertIn(
            "--mount=type=bind,target=/tmp/rvisor-uv/requirements.txt,source=requirements.txt",
            df,
        )
        self.assertIn(
            "--mount=type=bind,target=/tmp/rvisor-uv/pyproject.toml,source=pyproject.toml",
            df,
        )
        self.assertIn("uv pip install --system httpx 'pydantic>=2'", df)
        # Deterministic rendering.
        self.assertEqual(df, stage.named("py").to_recipe().to_dockerfile())

    def test_node_bun_preset(self) -> None:
        locked = presets.node_bun(lockfile=True, build_cmd="bun run build", cache_id="ui-bun")
        df_locked = locked.named("ui").to_recipe().to_dockerfile()
        self.assertIn("FROM oven/bun:1-slim AS ui", df_locked)
        self.assertIn("--mount=type=cache,id=ui-bun,target=/root/.bun/install/cache", df_locked)
        self.assertIn('COPY ["package.json","bun.lock","/app/"]', df_locked)
        self.assertIn("bun install --frozen-lockfile", df_locked)
        self.assertIn("bun run build", df_locked)

        pkgs = presets.node_bun(packages=("zod", "hono"))
        df_pkgs = pkgs.named("api").to_recipe().to_dockerfile()
        self.assertIn("bun add zod hono", df_pkgs)

        unlocked = presets.node_bun(lockfile=False)
        df_unlocked = unlocked.named("nolock").to_recipe().to_dockerfile()
        self.assertIn('COPY ["package.json","/app/"]', df_unlocked)
        self.assertIn("bun install\n", df_unlocked)

    def test_rust_preset(self) -> None:
        stage = presets.rust(
            base="rust:1.85-slim",
            features=("simd", "metrics"),
            release=True,
            binary="rv-hasher",
            workdir="/src",
            cache_prefix="my-cargo",
        )
        df = stage.named("rs").to_recipe().to_dockerfile()
        self.assertIn("FROM rust:1.85-slim AS rs", df)
        self.assertIn("--mount=type=cache,id=my-cargo-registry,target=/usr/local/cargo/registry", df)
        self.assertIn("--mount=type=cache,id=my-cargo-git,target=/usr/local/cargo/git", df)
        self.assertIn(
            "--mount=type=cache,id=my-cargo-target,target=/src/target,sharing=locked",
            df,
        )
        self.assertIn("cargo build --release --features simd,metrics --bin rv-hasher", df)
        self.assertIn("cp /src/target/release/rv-hasher /out/rv-hasher", df)


class ImageBakerExampleTests(unittest.TestCase):
    def test_build_polyglot_recipe_has_four_stages_and_caches(self) -> None:
        recipe = image_baker.build_polyglot_recipe()
        self.assertEqual(
            [s.name for s in recipe.stages],
            ["rust-helper", "web-assets", "py-app", "runtime"],
        )
        df = recipe.to_dockerfile()
        self.assertIn("FROM rust:1.85-slim AS rust-helper", df)
        self.assertIn("FROM oven/bun:1-slim AS web-assets", df)
        self.assertIn("FROM python:3.12-slim AS py-app", df)
        self.assertIn("FROM python:3.12-slim AS runtime", df)
        self.assertIn("COPY --from=rust-helper", df)
        self.assertIn("COPY --from=web-assets", df)
        self.assertIn("COPY --from=py-app", df)
        self.assertIn("id=baker-cargo-registry", df)
        self.assertIn("id=baker-cargo-target,target=/src/target,sharing=locked", df)
        self.assertIn("id=baker-bun", df)
        self.assertIn("id=baker-uv", df)

    def test_emit_dockerfile_and_demo_in_process(self) -> None:
        emitted = image_baker.bake_and_verify(emit_dockerfile=True)
        self.assertIsInstance(emitted, str)
        self.assertIn("FROM rust:1.85-slim AS rust-helper", emitted)

        result = image_baker.bake_and_verify(demo=True, name="test-bake", tier="spot", vcpus=2.0, ram_mib=2048)
        self.assertIsInstance(result, image_baker.BakeVerificationResult)
        assert isinstance(result, image_baker.BakeVerificationResult)
        self.assertEqual(result.mode, "demo")
        self.assertTrue(result.sandbox_verified)
        self.assertEqual(result.payload["tier"], "spot")
        self.assertEqual(result.payload["vcpus"], 2.0)
        self.assertEqual(result.payload["ram_mib"], 2048)
        assert result.cold_bake is not None and result.warm_bake is not None
        self.assertEqual(result.cold_bake.cache_hits, 0)
        self.assertGreater(result.warm_bake.cache_hits, 0)
        self.assertLess(result.warm_bake.duration_ms, result.cold_bake.duration_ms)

        # Deterministic across runs.
        result2 = image_baker.bake_and_verify(demo=True, name="test-bake", tier="spot", vcpus=2.0, ram_mib=2048)
        self.assertEqual(result, result2)

    def test_cli_subprocess_emit_dockerfile_and_demo(self) -> None:
        env = dict(os.environ)
        env["PYTHONPATH"] = str(REPO_ROOT / "python" / "src")
        script = str(REPO_ROOT / "examples" / "image_baker" / "bake.py")

        emit_proc = subprocess.run(
            [sys.executable, script, "--emit-dockerfile"],
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("FROM rust:1.85-slim AS rust-helper", emit_proc.stdout)
        self.assertIn("FROM python:3.12-slim AS runtime", emit_proc.stdout)

        demo_proc = subprocess.run(
            [sys.executable, script, "--demo", "--json"],
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        parsed = json.loads(demo_proc.stdout)
        self.assertEqual(parsed["mode"], "demo")
        self.assertTrue(parsed["sandbox_verified"])
        self.assertEqual(parsed["cold_bake"]["cache_hits"], 0)
        self.assertEqual(parsed["warm_bake"]["cache_misses"], 0)

    def test_simulated_live_bake_and_sandbox_boot_flow(self) -> None:
        calls: list[tuple[str, str]] = []
        poll_count = 0

        class FakeTransport:
            def request(self, method: str, path: str, **kwargs: object) -> RawHttpResponse:
                calls.append((method, path))
                self.last_body = kwargs.get("body")
                return RawHttpResponse(
                    status=201,
                    reason="Created",
                    headers={"content-type": "application/json"},
                    body=json.dumps({"context": "01" + ("cd" * 32)}).encode("utf-8"),
                )

        class FakeClient:
            def __init__(self) -> None:
                self._transport = FakeTransport()

            def _base_headers(self, *, has_json_body: bool = False, extra: dict[str, str] | None = None) -> dict[str, str]:
                headers: dict[str, str] = {}
                if has_json_body:
                    headers["Content-Type"] = "application/json"
                if extra:
                    headers.update(extra)
                return headers

            def _request(self, method: str, path: str, *, json_body: dict[str, object] | None = None) -> RawHttpResponse:
                nonlocal poll_count
                calls.append((method, path))
                if method == "POST" and path == "/v1/image-builds":
                    assert json_body is not None
                    assert json_body["tier"] == "spot"
                    assert json_body["vcpus"] == 2.0
                    assert json_body["ram_mib"] == 2048
                    return RawHttpResponse(
                        status=202,
                        reason="Accepted",
                        headers={},
                        body=json.dumps({"job_id": "job_live_123"}).encode("utf-8"),
                    )
                if method == "GET" and path == "/v1/image-builds/job_live_123":
                    poll_count += 1
                    state = "running" if poll_count == 1 else "exited"
                    body: dict[str, object] = {"id": "job_live_123", "state": state}
                    if state == "exited":
                        body["exit"] = {"reason": "exited", "exit_code": 0, "exit_count": 1}
                        body["image"] = "image-00000000000000000001"
                    return RawHttpResponse(
                        status=200,
                        reason="OK",
                        headers={},
                        body=json.dumps(body).encode("utf-8"),
                    )
                raise AssertionError(f"unexpected request: {method} {path}")

        class FakeExecResult:
            exit_code = 0
            stdout = "rv-hasher 0.1.0\nPython 3.12.7\n"

        class FakeSandbox:
            def __init__(self) -> None:
                self.terminated = False
                self.exec_commands: list[object] = []

            def exec(self, cmd: object) -> FakeExecResult:
                self.exec_commands.append(cmd)
                return FakeExecResult()

            def terminate(self) -> None:
                self.terminated = True

        fake_client = FakeClient()
        fake_sandbox = FakeSandbox()

        with mock.patch("rvisor.Sandbox.create", return_value=fake_sandbox) as mock_create:
            result = image_baker.bake_and_verify(
                demo=False,
                client=fake_client,
                name="live-test",
                poll_interval=0.001,
            )

        assert isinstance(result, image_baker.BakeVerificationResult)
        self.assertEqual(result.mode, "live")
        self.assertEqual(result.job_id, "job_live_123")
        self.assertEqual(result.image_id, "image-00000000000000000001")
        self.assertTrue(result.sandbox_verified)
        self.assertTrue(fake_sandbox.terminated)
        mock_create.assert_called_once_with(image="image-00000000000000000001", client=fake_client)
        self.assertEqual(
            calls,
            [
                ("POST", "/v1/image-builds/contexts"),
                ("POST", "/v1/image-builds"),
                ("GET", "/v1/image-builds/job_live_123"),
                ("GET", "/v1/image-builds/job_live_123"),
            ],
        )

    def test_poll_build_raises_on_nonzero_exit_and_stage_name_rejects_trailing_newline(self) -> None:
        from rvisor.transport import RawHttpResponse

        with self.assertRaises(ValueError):
            ImageRecipe.from_oci("alpine:3.20", stage="builder\n").validate()
        with self.assertRaises(ValueError):
            ImageRecipe.from_oci("alpine:3.20").to_build_payload(vcpus=float("nan"))

        class FailingClient:
            def _request(self, method: str, path: str, **kwargs: object) -> RawHttpResponse:
                return RawHttpResponse(
                    status=200,
                    reason="OK",
                    headers={},
                    body=json.dumps(
                        {
                            "id": "build-00000000000000000002",
                            "state": "exited",
                            "exit": {"reason": "exited", "exit_code": 2},
                        }
                    ).encode("utf-8"),
                )

        with self.assertRaises(RuntimeError) as ctx:
            image_baker._poll_build(FailingClient(), "build-00000000000000000002", poll_interval=0.001)
        self.assertIn("exit_code=2", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
