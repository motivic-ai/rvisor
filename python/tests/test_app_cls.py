"""Unit and integration tests for `rvisor.app_cls` (Wave 2B #2900)."""

from __future__ import annotations

import os
import signal
import tempfile
import unittest
from pathlib import Path

from rvisor.app_cls import (
    AmbiguousHeaderError,
    ClsBlueprint,
    ClsRuntime,
    GuestEvents,
    InvalidRewrittenUriError,
    ServerTemplate,
    VariantMatch,
    VariantRoutingConfig,
    VariantRule,
    cls,
    detect_restore_origin,
    method,
    on_exit,
    on_init,
    on_restore,
    parse_guest_events,
    read_guest_events,
    signal_guest_ready,
    validate_variant_name,
)


class TestGuestEventsAndReady(unittest.TestCase):
    def test_parse_key_equals_value_and_guestfs_space_format(self) -> None:
        ev_eq = parse_guest_events("resumes=2\nclones=5\nforks=1\n")
        self.assertEqual(ev_eq, GuestEvents(resumes=2, clones=5, forks=1, maintenance=0))

        ev_space = parse_guest_events("cloned 3\nresumed 1\nforked 4\nmaintenance 2\ncustom_counter 9\n")
        self.assertEqual(ev_space, GuestEvents(resumes=1, clones=3, forks=4, maintenance=2))

        self.assertEqual(parse_guest_events("\n  \n"), GuestEvents())

    def test_parse_guest_events_rejects_malformed_and_duplicates(self) -> None:
        for bad in [
            "clones",
            "clones=abc",
            "clones=-1",
            "clones=1=2",
            "clones 1 extra",
            "clones=1\ncloned 2\n",
        ]:
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    parse_guest_events(bad)

    def test_read_guest_events_missing_file_returns_zeros(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "events"
            self.assertEqual(read_guest_events(missing), GuestEvents())

    def test_detect_restore_origin_priority(self) -> None:
        base = GuestEvents(resumes=0, clones=0, forks=0)
        self.assertIsNone(detect_restore_origin(base, base))
        self.assertEqual(
            detect_restore_origin(base, GuestEvents(resumes=1, clones=0, forks=0)),
            "restore",
        )
        self.assertEqual(
            detect_restore_origin(base, GuestEvents(resumes=1, clones=1, forks=0)),
            "clone",
        )
        self.assertEqual(
            detect_restore_origin(base, GuestEvents(resumes=1, clones=1, forks=1)),
            "fork",
        )

    def test_signal_guest_ready_writes_file_and_handles_missing_parent(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ready = Path(tmp) / "ready"
            self.assertTrue(signal_guest_ready(ready))
            self.assertEqual(ready.read_text(encoding="utf-8"), "1\n")

            missing_parent = Path(tmp) / "does-not-exist" / "ready"
            self.assertFalse(signal_guest_ready(missing_parent))


class TestClsBlueprintAndLocalTesting(unittest.TestCase):
    def test_plain_local_instantiation_and_shared_self_state(self) -> None:
        @cls(
            name="embedder",
            image="rvisor-image://embed:v1",
            gpu="l4",
            vcpus=4,
            ram_mib=8192,
            env={"MODEL": "bge-small"},
            mounts={"/models": {"volume": "weights", "ro": True}},
            min_replicas=1,
            max_replicas=8,
            port=8080,
        )
        class Embedder:
            def __init__(self, prefix: str = "v1") -> None:
                self.prefix = prefix
                self.calls = 0

            @on_init
            def boot(self, origin: str) -> None:
                self.origin = origin

            @method
            def embed(self, text: str) -> str:
                self.calls += 1
                return f"{self.prefix}:{text}:{self.calls}"

            @method(name="batch_embed", batch=True, max_batch_size=16, wait_ms=10)
            def embed_many(self, texts: list[str]) -> list[str]:
                self.calls += len(texts)
                return [f"{self.prefix}:{t}" for t in texts]

            def _internal(self) -> str:
                return "secret"

        self.assertIsInstance(Embedder, ClsBlueprint)
        # Direct local instantiation works like a plain Python class with zero magic.
        local = Embedder(prefix="local")
        self.assertEqual(local.embed("hi"), "local:hi:1")
        self.assertEqual(local.embed("yo"), "local:yo:2")
        self.assertEqual(local.embed_many(["a", "b"]), ["local:a", "local:b"])
        self.assertEqual(local.calls, 4)

        spec = Embedder.spec()
        self.assertEqual(spec.name, "embedder")
        self.assertEqual(spec.class_name, "Embedder")
        self.assertTrue(spec.init_snapshot)
        self.assertTrue(spec.has_on_init)
        self.assertFalse(spec.has_on_restore)
        self.assertFalse(spec.has_on_exit)
        self.assertEqual(set(spec.methods.keys()), {"embed", "batch_embed"})
        self.assertTrue(spec.methods["batch_embed"].batch)
        self.assertEqual(spec.methods["batch_embed"].max_batch_size, 16)
        spec_dict = spec.to_dict()
        self.assertEqual(spec_dict["port"], 8080)
        self.assertEqual(spec_dict["gpu"], "l4")

    def test_cls_validation_errors(self) -> None:
        with self.assertRaises(ValueError):

            @cls
            class NoMethods:
                def helper(self) -> int:
                    return 1

        with self.assertRaises(ValueError):

            @cls
            class DuplicateMethodNames:
                @method(name="predict")
                def a(self) -> int:
                    return 1

                @method(name="predict")
                def b(self) -> int:
                    return 2

        with self.assertRaises(ValueError):

            @method
            def _private(self) -> None:
                pass


class TestClsRuntimeLifecycle(unittest.TestCase):
    def test_full_lifecycle_init_restore_clone_fork_dispatch_and_sigterm_maintenance(self) -> None:
        events_log: list[tuple[str, str]] = []

        @cls(name="llm-pool", init_snapshot=True)
        class ModelWorker:
            def __init__(self, tag: str) -> None:
                self.tag = tag
                self.counter = 0

            @on_init
            def load_weights(self, origin: str) -> None:
                events_log.append(("init", origin))

            @on_restore
            def refresh_rng(self, origin: str) -> None:
                events_log.append(("restore", origin))

            @on_exit
            def flush_metrics(self, reason: str) -> None:
                events_log.append(("exit", reason))

            @method
            def predict(self, prompt: str, *, scale: int = 1) -> dict[str, object]:
                self.counter += scale
                return {"tag": self.tag, "prompt": prompt, "counter": self.counter}

            @method(name="status")
            def get_status(self) -> int:
                return self.counter

            def unexported_helper(self) -> str:
                return "should-not-be-callable"

        with tempfile.TemporaryDirectory() as tmp:
            guest_dir = Path(tmp)
            events_file = guest_dir / "events"
            ready_file = guest_dir / "ready"
            maint_file = guest_dir / "maintenance"

            events_file.write_text("resumes=0\nclones=0\nforks=0\n", encoding="utf-8")

            rt = ClsRuntime(
                ModelWorker,
                init_args=("v1",),
                guest_dir=guest_dir,
                job_id="job-123",
                variant="llama-70b",
                auto_poll_lifecycle=False,
            )
            try:
                instance = rt.start()
                self.assertEqual(instance.tag, "v1")
                self.assertTrue(rt.ready_signaled)
                self.assertTrue(ready_file.is_file())
                self.assertEqual(ready_file.read_text(encoding="utf-8"), "1\n")
                self.assertEqual(events_log, [("init", "cold_boot")])
                self.assertEqual(rt.lifecycle_context.origin, "cold_boot")
                self.assertEqual(rt.lifecycle_context.job_id, "job-123")
                self.assertEqual(rt.lifecycle_context.variant, "llama-70b")

                # Unchanged events -> None
                self.assertIsNone(rt.poll_lifecycle())

                # Clone event
                events_file.write_text("resumes=0\nclones=1\nforks=0\n", encoding="utf-8")
                self.assertEqual(rt.poll_lifecycle(), "clone")
                self.assertEqual(events_log[-1], ("restore", "clone"))

                # Fork event
                events_file.write_text("resumes=0\nclones=1\nforks=1\n", encoding="utf-8")
                self.assertEqual(rt.poll_lifecycle(), "fork")
                self.assertEqual(events_log[-1], ("restore", "fork"))

                # Resume event
                events_file.write_text("resumes=1\nclones=1\nforks=1\n", encoding="utf-8")
                self.assertEqual(rt.poll_lifecycle(), "restore")
                self.assertEqual(events_log[-1], ("restore", "restore"))

                # Guestfs space-separated format also works seamlessly
                events_file.write_text("resumed 1\ncloned 2\nforked 1\n", encoding="utf-8")
                self.assertEqual(rt.poll_lifecycle(), "clone")
                self.assertEqual(events_log[-1], ("restore", "clone"))

                # Dispatch exported methods shares `self` state
                r1 = rt.dispatch("predict", ("hello",), {"scale": 2})
                self.assertEqual(r1, {"tag": "v1", "prompt": "hello", "counter": 2})
                self.assertEqual(rt.dispatch("status"), 2)

                # Dispatch envelope
                env_ok = rt.dispatch_envelope(
                    {"method": "predict", "args": ["world"], "kwargs": {"scale": 3}}
                )
                self.assertEqual(
                    env_ok,
                    {"ok": True, "result": {"tag": "v1", "prompt": "world", "counter": 5}},
                )
                env_err = rt.dispatch_envelope({"method": "unexported_helper"})
                self.assertFalse(env_err["ok"])
                self.assertEqual(env_err["error_type"], "KeyError")

                # Reject non-@method, private, lifecycle, and dunder attributes
                for forbidden in (
                    "unexported_helper",
                    "load_weights",
                    "refresh_rng",
                    "flush_metrics",
                    "__init__",
                    "__class__",
                    "_private",
                ):
                    with self.subTest(forbidden=forbidden):
                        with self.assertRaises(KeyError):
                            rt.dispatch(forbidden)

                # 4-token /run/rvisor/maintenance + SIGTERM invokes on_exit("quota_exhausted") once
                maint_file.write_text(
                    "ev-42 terminate 5000 quota_exhausted\n",
                    encoding="utf-8",
                )
                os.kill(os.getpid(), signal.SIGTERM)

                self.assertTrue(rt.exited)
                self.assertEqual(rt.exit_reason, "quota_exhausted")
                exit_calls = [entry for entry in events_log if entry[0] == "exit"]
                self.assertEqual(exit_calls, [("exit", "quota_exhausted")])

                # Subsequent explicit shutdown is a no-op (idempotent)
                self.assertFalse(rt.shutdown(reason="second_call"))
                exit_calls_after = [entry for entry in events_log if entry[0] == "exit"]
                self.assertEqual(exit_calls_after, [("exit", "quota_exhausted")])
            finally:
                rt.shutdown()

    def test_zero_arg_hook_signatures_and_plain_class_runtime(self) -> None:
        called: list[str] = []

        class ZeroArgWorker:
            @on_init
            def init_hook(self) -> None:
                called.append("init")

            @on_restore
            def restore_hook(self) -> None:
                called.append("restore")

            @on_exit
            def exit_hook(self) -> None:
                called.append("exit")

            @method
            def ping(self) -> str:
                return "pong"

        with tempfile.TemporaryDirectory() as tmp:
            guest_dir = Path(tmp)
            events_file = guest_dir / "events"
            events_file.write_text("clones=0\n", encoding="utf-8")

            with ClsRuntime(
                ZeroArgWorker,
                guest_dir=guest_dir,
                install_signal_handlers=False,
                auto_poll_lifecycle=True,
            ) as rt:
                self.assertEqual(called, ["init"])
                events_file.write_text("clones=1\n", encoding="utf-8")
                # auto_poll_lifecycle triggers restore_hook before dispatch
                self.assertEqual(rt.dispatch("ping"), "pong")
                self.assertEqual(called, ["init", "restore"])

            self.assertEqual(called, ["init", "restore", "exit"])


class TestVariantPoolsAndServerTemplate(unittest.TestCase):
    def test_cls_blueprint_pool_inheritance_and_validation(self) -> None:
        base_env = {"LOG_LEVEL": "info", "MODEL": "base"}
        base_mounts = {"/cache": {"volume": "hf-cache", "ro": False}}

        @cls(
            name="llm",
            image="rvisor-image://vllm:v1",
            gpu="h100",
            vcpus=8,
            ram_mib=32768,
            env=base_env,
            mounts=base_mounts,
            init_snapshot=True,
        )
        class LLM:
            @method
            def generate(self, prompt: str) -> str:
                return prompt

        p70 = LLM.pool(
            "llama-70b",
            env={"MODEL": "meta-llama/70b", "TP": "2"},
            mounts={"/weights": {"volume": "llama70", "ro": True}},
            gpu="h100-80gb",
            min_replicas=1,
            max_replicas=4,
            routing_rule=VariantRule.header_exact("X-Model", "llama-70b", "llama-70b"),
        )
        self.assertEqual(p70.service_id, "llm--llama-70b")
        self.assertEqual(p70.env, {"LOG_LEVEL": "info", "MODEL": "meta-llama/70b", "TP": "2"})
        self.assertIn("/cache", p70.mounts)
        self.assertIn("/weights", p70.mounts)
        self.assertEqual(p70.gpu, "h100-80gb")
        self.assertTrue(p70.base_snapshot_enabled)
        self.assertTrue(p70.variant_init_snapshot_enabled)
        # Base env/mounts remain untouched
        self.assertEqual(LLM.spec().env, {"LOG_LEVEL": "info", "MODEL": "base"})
        self.assertEqual(list(LLM.spec().mounts.keys()), ["/cache"])

        # Duplicate variant rejected
        with self.assertRaises(ValueError):
            LLM.pool("llama-70b")

        # Invalid variant names rejected
        for bad in ("", "has space", "bad/slash", "a" * 65, "bad\nline", "café"):
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    validate_variant_name(bad)
                with self.assertRaises(ValueError):
                    LLM.pool(bad)

    def test_server_template_pools_snapshots_and_deploy_spec(self) -> None:
        tpl = ServerTemplate(
            "vllm-gateway",
            image="rvisor-image://vllm:0.6",
            command=["python3", "-m", "vllm.entrypoints.openai.api_server"],
            port=8000,
            env={"HF_HUB_OFFLINE": "1", "DTYPE": "bfloat16"},
            mounts={"/cache": {"volume": "shared-cache", "ro": False}},
            vcpus=8,
            ram_mib=32768,
            gpu="a100",
            base_snapshot=True,
            init_snapshot=True,
            default_variant="qwen-32b",
        )
        p_llama = tpl.pool(
            "llama-70b",
            env={"MODEL": "llama-70b"},
            mounts={"/weights": {"volume": "llama-70b", "ro": True}},
            gpu="h100",
            min_replicas=1,
            max_replicas=6,
            routing_rule=VariantRule.path_prefix("/llama-70b", "llama-70b", strip_prefix=True),
        )
        p_qwen = tpl.pool(
            "qwen-32b",
            env={"MODEL": "qwen-32b"},
            init_snapshot=False,
            routing_rule=VariantRule.header_exact("X-Model", "qwen-32b", "qwen-32b"),
        )
        tpl.add_rule(VariantRule.header_dispatch("X-Rvisor-Variant"))

        self.assertEqual(p_llama.snapshot_strategy, "two_stage_hierarchical")
        self.assertTrue(p_llama.base_snapshot_enabled)
        self.assertTrue(p_llama.variant_init_snapshot_enabled)

        self.assertEqual(p_qwen.snapshot_strategy, "base_only")
        self.assertTrue(p_qwen.base_snapshot_enabled)
        self.assertFalse(p_qwen.variant_init_snapshot_enabled)
        self.assertEqual(p_qwen.gpu, "a100")
        self.assertEqual(p_qwen.env["HF_HUB_OFFLINE"], "1")
        self.assertEqual(p_qwen.env["MODEL"], "qwen-32b")

        # Duplicate variant rejected
        with self.assertRaises(ValueError):
            tpl.pool("llama-70b")

        spec = tpl.to_deploy_spec()
        self.assertEqual(spec["name"], "vllm-gateway")
        self.assertEqual(spec["snapshots"]["base_snapshot_enabled"], True)
        self.assertEqual(
            spec["pools"]["llama-70b"]["snapshots"]["strategy"],
            "two_stage_hierarchical",
        )
        ingress = spec["ingress"]
        self.assertEqual(ingress["default_variant"], "qwen-32b")
        self.assertEqual(len(ingress["variants"]), 2)
        self.assertEqual(len(ingress["variant_rules"]), 3)


class TestVariantRoutingParity(unittest.TestCase):
    """Parity tests matching `crates/rvisor-infra-edge/src/service_router/variant_test.rs`."""

    def test_header_exact_dispatch_duplicate_and_fail_closed_unknown(self) -> None:
        cfg = VariantRoutingConfig(
            rules=[
                VariantRule.header_exact("X-Model", "llama-70b", "llama-70b"),
                VariantRule.header_dispatch("X-Rvisor-Variant"),
            ],
            variants={"llama-70b": {"service_id": "svc--llama-70b"}, "qwen-32b": {"service_id": "svc--qwen-32b"}},
            default_variant="qwen-32b",
        )
        cfg.validate()

        # HeaderExact: case-insensitive name + trimmed value
        self.assertEqual(
            cfg.match_request({"x-model": "  llama-70b  "}, "/v1/chat"),
            VariantMatch(variant="llama-70b"),
        )

        # HeaderExact duplicate fails closed with 400 AmbiguousHeaderError
        with self.assertRaises(AmbiguousHeaderError) as ctx:
            cfg.match_request(
                [("X-Model", "llama-70b"), ("x-model", "llama-70b")],
                "/v1/chat",
            )
        self.assertEqual(ctx.exception.status_code, 400)

        # HeaderDispatch matches registered variant
        self.assertEqual(
            cfg.match_request({"X-Rvisor-Variant": "qwen-32b"}, "/v1/chat"),
            VariantMatch(variant="qwen-32b"),
        )

        # HeaderDispatch with unknown variant MUST return None (404), NOT default_variant!
        self.assertIsNone(
            cfg.match_request({"X-Rvisor-Variant": "does-not-exist"}, "/v1/chat")
        )
        # Empty HeaderDispatch also fails closed (404)
        self.assertIsNone(
            cfg.match_request({"X-Rvisor-Variant": "   "}, "/v1/chat")
        )

        # HeaderDispatch duplicate fails closed with 400
        with self.assertRaises(AmbiguousHeaderError):
            cfg.match_request(
                {"X-Rvisor-Variant": ["llama-70b", "qwen-32b"]},
                "/v1/chat",
            )

        # Absent headers fall through to default_variant
        self.assertEqual(
            cfg.match_request({}, "/v1/chat"),
            VariantMatch(variant="qwen-32b"),
        )

    def test_path_prefix_segment_boundary_strip_query_and_double_slash(self) -> None:
        cfg = VariantRoutingConfig(
            rules=[
                VariantRule.path_prefix("/llama-70b/", "llama-70b", strip_prefix=True),
                VariantRule.path_prefix("/raw", "raw", strip_prefix=False),
            ],
            variants=["llama-70b", "raw", "root"],
        )
        cfg.validate()

        # Strip prefix + preserve query string
        self.assertEqual(
            cfg.match_request({}, "/llama-70b/v1/chat?k=v"),
            VariantMatch(variant="llama-70b", rewritten_path="/v1/chat?k=v"),
        )

        # Exact prefix -> "/"
        self.assertEqual(
            cfg.match_request({}, "/llama-70b"),
            VariantMatch(variant="llama-70b", rewritten_path="/"),
        )

        # Exact prefix with query -> "/?foo=bar"
        self.assertEqual(
            cfg.match_request({}, "/llama-70b?foo=bar"),
            VariantMatch(variant="llama-70b", rewritten_path="/?foo=bar"),
        )

        # Full URL preserves scheme + authority
        self.assertEqual(
            cfg.match_request(
                {},
                "https://llm.apps.rvisor.test/llama-70b/v1/models?all=1",
            ),
            VariantMatch(
                variant="llama-70b",
                rewritten_path="https://llm.apps.rvisor.test/v1/models?all=1",
            ),
        )

        # Double-slash after prefix MUST be rejected (prevents scheme-relative confusion)
        with self.assertRaises(InvalidRewrittenUriError) as ctx:
            cfg.match_request({}, "/llama-70b//evil.com/x")
        self.assertEqual(ctx.exception.status_code, 400)

        # Segment boundary: "/llama-70b2/v1/chat" MUST NOT match "/llama-70b"
        self.assertIsNone(cfg.match_request({}, "/llama-70b2/v1/chat"))

        # strip_prefix=False preserves original URI (rewritten_path is None)
        self.assertEqual(
            cfg.match_request({}, "/raw/v1/completions"),
            VariantMatch(variant="raw", rewritten_path=None),
        )

        # Root prefix "/" matches any path without rewrite
        root_cfg = VariantRoutingConfig(
            rules=[VariantRule.path_prefix("/", "root", strip_prefix=True)],
            variants=["root"],
        )
        self.assertEqual(
            root_cfg.match_request({}, "/anything/here?x=1"),
            VariantMatch(variant="root", rewritten_path=None),
        )

    def test_fallback_to_primary_and_validation_and_ingress_schema(self) -> None:
        cfg_closed = VariantRoutingConfig(variants=["v1"])
        self.assertIsNone(cfg_closed.match_request({}, "/x"))

        cfg_fb = VariantRoutingConfig(variants=["v1"], fallback_to_primary_pool=True)
        self.assertEqual(
            cfg_fb.match_request({}, "/x"),
            VariantMatch(variant=None, is_primary_fallback=True),
        )

        # Invalid header names / empty values / CR-LF rejected
        for bad_hdr in ("", "bad header", "X-Bad\r\n"):
            with self.assertRaises(ValueError):
                VariantRule.header_dispatch(bad_hdr)
        with self.assertRaises(ValueError):
            VariantRule.header_exact("X-Model", "", "v1")
        with self.assertRaises(ValueError):
            VariantRule.header_exact("X-Model", "bad\r\nval", "v1")

        # Invalid path prefixes rejected
        for bad_prefix in (
            "",
            "no-leading-slash",
            "/has?query",
            "/has#frag",
            "/has/../dotdot",
            "/double//slash",
            "/has space",
        ):
            with self.subTest(bad_prefix=bad_prefix):
                with self.assertRaises(ValueError):
                    VariantRule.path_prefix(bad_prefix, "v1")

        # Unknown rule variant or default_variant rejected
        with self.assertRaises(ValueError):
            VariantRoutingConfig(
                rules=[VariantRule.header_exact("X-Model", "v2", "v2")],
                variants=["v1"],
            ).validate()
        with self.assertRaises(ValueError):
            VariantRoutingConfig(
                variants=["v1"],
                default_variant="missing",
            ).validate()

        # Ingress dict exact JSON schema check
        cfg = VariantRoutingConfig(
            rules=[
                VariantRule.header_exact("X-Model", "qwen-32b", "qwen-32b"),
                VariantRule.header_dispatch("X-Rvisor-Variant"),
                VariantRule.path_prefix("/llama-70b/", "llama-70b", strip_prefix=True),
            ],
            variants={
                "llama-70b": {"service_id": "svc-llm--llama-70b"},
                "qwen-32b": {"service_id": "svc-llm--qwen-32b"},
            },
            default_variant="llama-70b",
        )
        ingress = cfg.to_ingress_dict()
        self.assertEqual(set(ingress.keys()), {"variants", "variant_rules", "default_variant"})
        self.assertEqual(ingress["default_variant"], "llama-70b")
        self.assertEqual(
            ingress["variant_rules"],
            [
                {
                    "kind": "header_exact",
                    "header_name": "X-Model",
                    "value": "qwen-32b",
                    "variant": "qwen-32b",
                },
                {
                    "kind": "header_dispatch",
                    "header_name": "X-Rvisor-Variant",
                },
                {
                    "kind": "path_prefix",
                    "prefix": "/llama-70b",
                    "strip_prefix": True,
                    "variant": "llama-70b",
                },
            ],
        )
        self.assertEqual(
            [v["variant"] for v in ingress["variants"]],
            ["llama-70b", "qwen-32b"],
        )

    def test_init_snapshot_barrier_restore_on_init_failure_and_mounts_deepcopy(self) -> None:
        from unittest import mock
        from rvisor import app_cls

        with tempfile.TemporaryDirectory() as tmp:
            guest_dir = Path(tmp)
            events_path = guest_dir / "events"
            events_path.write_text("resumes=0\nclones=0\nforks=0\n", encoding="utf-8")

            seen: list[str] = []

            @cls(name="snap-worker", init_snapshot=True)
            class SnapWorker:
                @on_init
                def init_fn(self, origin: str) -> None:
                    seen.append(f"init:{origin}")

                @on_restore
                def restore_fn(self, origin: str) -> None:
                    seen.append(f"restore:{origin}")

                @method
                def ping(self) -> str:
                    return "pong"

            real_signal_ready = app_cls.signal_guest_ready

            def fake_ready_and_clone_resume(path: str | Path) -> bool:
                ok = real_signal_ready(path)
                # Simulate warden freezing at /run/rvisor/ready and resuming as a clone.
                events_path.write_text("resumes=0\nclones=1\nforks=0\n", encoding="utf-8")
                return ok

            rt = SnapWorker.runtime(guest_dir=guest_dir, install_signal_handlers=False)
            with mock.patch.object(app_cls, "signal_guest_ready", side_effect=fake_ready_and_clone_resume):
                rt.start()
            self.assertEqual(seen, ["init:cold_boot"])
            # First dispatch must detect the clone bump that occurred at the ready barrier!
            self.assertEqual(rt.dispatch("ping"), "pong")
            self.assertEqual(seen, ["init:cold_boot", "restore:clone"])
            rt.shutdown()

            # @on_init failure must not leave ClsRuntime half-started.
            @cls(name="failing-worker", init_snapshot=True)
            class FailingWorker:
                @on_init
                def init_fn(self) -> None:
                    raise RuntimeError("boom")

                @method
                def ping(self) -> str:
                    return "ok"

            bad_rt = FailingWorker.runtime(guest_dir=guest_dir, install_signal_handlers=False)
            with self.assertRaisesRegex(RuntimeError, "boom"):
                bad_rt.start()
            with self.assertRaises(RuntimeError):
                bad_rt.dispatch("ping")

            # Nested dicts inside ServerTemplate mounts must be deep-copied (no aliasing).
            base_mounts = {"/models": {"options": {"read_only": True}}}
            tmpl = ServerTemplate(
                "llm-deepcopy",
                image="rvisor/vllm:latest",
                command=["vllm", "serve"],
                mounts=base_mounts,
            )
            override_mounts = {"/cache": {"options": {"size_mib": 512}}}
            pool = tmpl.pool("v1", mounts=override_mounts)
            base_mounts["/models"]["options"]["read_only"] = False
            override_mounts["/cache"]["options"]["size_mib"] = 9999
            self.assertTrue(pool.mounts["/models"]["options"]["read_only"])
            self.assertEqual(pool.mounts["/cache"]["options"]["size_mib"], 512)
            # Mutating pool.mounts must not affect template.mounts either.
            pool.mounts["/models"]["options"]["read_only"] = False
            self.assertTrue(tmpl.mounts["/models"]["options"]["read_only"])


if __name__ == "__main__":
    unittest.main()
