"""Unit, mock-server, and optional live tests for `rvisor.registry.RegistryClient`."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import unittest

import rvisor
from rvisor.admin import RegistryClient
from rvisor.errors import ApiError, NotFoundError, UnsupportedOperationError
from rvisor.registry import (
    BuildEntry,
    BuildListResponse,
    ClearBaseImageResponse,
    CreateFamilyResponse,
    DeleteBuildResponse,
    DeleteProfileResponse,
    DeleteSnapshotResponse,
    DeleteTemplateResponse,
    DropFamilySnapshotResponse,
    FamilyGcReport,
    FamilyListResponse,
    FamilySnapshotLease,
    GcReport,
    ProfileHint,
    RegistrySnapshot,
    RetireTemplateEpochResponse,
    TemplateEntry,
    TemplateResolution,
    validate_segment,
)


def _blob_key(fill: int) -> str:
    return "d/" + (f"{fill:02x}" * 32)


class TestRegistryValidationAndTypes(unittest.TestCase):
    def test_top_level_export(self) -> None:
        self.assertIs(rvisor.admin.RegistryClient, RegistryClient)
        self.assertIn("RegistryClient", rvisor.admin.__all__)

    def test_validate_segment(self) -> None:
        for good in ("ubuntu-24.04", "snap_01", "v1.2.3", "a~b"):
            self.assertEqual(validate_segment(good, "name"), good)
        for bad in (
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "a?b=1",
            "a#frag",
            "a b",
            " lead",
            "trail ",
            "a\nb",
            "a\x00b",
            "a%2fb",
            "a&b",
        ):
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                validate_segment(bad, "name")

    def test_client_side_validation_before_network(self) -> None:
        with RegistryClient("http://127.0.0.1:1") as client:
            with self.assertRaises(ValueError):
                client.get_template("../etc")
            with self.assertRaises(ValueError):
                client.get_snapshot("bad/id")
            with self.assertRaises(ValueError):
                client.clear_family_base_image(0)
            with self.assertRaises(ValueError):
                client.drop_family_snapshot(0, _blob_key(0x11))
            with self.assertRaises(ValueError):
                client.drop_family_snapshot(1, "../escape")
            with self.assertRaises(ValueError):
                client.register_family_snapshot(1, _blob_key(0x11), pinned=False, ttl_ms=None)
            with self.assertRaises(ValueError):
                client.publish_template("ok", _blob_key(0x11), schema_epoch=True)  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                client.publish_template("ok", _blob_key(0x11), min_build="")
            with self.assertRaises(ValueError):
                client.resolve_template_epoch_range("ok", 5, 2)
            with self.assertRaises(ValueError):
                client.register_build("v1", _blob_key(0x11), 4, 2)
            with self.assertRaises(ValueError):
                client.register_build("../bad", _blob_key(0x11), 1, 2)
            with self.assertRaises(ValueError):
                client.set_build_active("v1", "yes")  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                client.delete_build("bad/ver")

    def test_dataclass_from_dict_roundtrips(self) -> None:
        tmpl = TemplateEntry.from_dict(
            {
                "name": "py3",
                "current_manifest": "d/11",
                "schema_epoch": 2,
                "pinned_manifests": [{"schema_epoch": 1, "manifest": "d/00"}],
                "shape_class": 4,
                "min_build": "0.2.0",
            }
        )
        self.assertEqual(tmpl.name, "py3")
        self.assertEqual(len(tmpl.pinned_manifests), 1)
        self.assertEqual(tmpl.shape_class, 4)

        res = TemplateResolution.from_dict(
            {"name": "py3", "schema_epoch": 1, "manifest": "d/00"}
        )
        self.assertIsNone(res.shape_class)

        self.assertTrue(DeleteTemplateResponse.from_dict({"deleted": True, "name": "py3"}).deleted)
        self.assertTrue(
            RetireTemplateEpochResponse.from_dict(
                {"retired": True, "name": "py3", "schema_epoch": 1}
            ).retired
        )

        bld = BuildEntry.from_dict(
            {
                "build_version": "v1",
                "build_index": "i/aa",
                "min_schema_epoch": 1,
                "max_schema_epoch": 3,
                "active": True,
            }
        )
        self.assertEqual(bld.build_version, "v1")
        self.assertTrue(bld.active)
        blist = BuildListResponse.from_dict(
            {
                "builds": [
                    {
                        "build_version": "v1",
                        "build_index": "i/aa",
                        "min_schema_epoch": 1,
                        "max_schema_epoch": 3,
                        "active": False,
                    }
                ]
            }
        )
        self.assertEqual(len(blist.builds), 1)
        self.assertFalse(blist.builds[0].active)
        self.assertTrue(
            DeleteBuildResponse.from_dict({"deleted": True, "build_version": "v1"}).deleted
        )

        snap = RegistrySnapshot.from_dict(
            {
                "snapshot_id": "s1",
                "tenant_id": 7,
                "manifest": "d/22",
                "created_unix_ms": 1000,
                "expires_unix_ms": None,
            }
        )
        self.assertEqual(snap.tenant_id, 7)
        self.assertTrue(
            DeleteSnapshotResponse.from_dict({"deleted": True, "snapshot_id": "s1"}).deleted
        )

        cf = CreateFamilyResponse.from_dict({"family_id": 3, "base_image": "d/33"})
        self.assertEqual(cf.family_id, 3)

        fl = FamilyListResponse.from_dict(
            {
                "count": 1,
                "families": [
                    {
                        "family_id": 3,
                        "base_image": None,
                        "live_snapshot_count": 2,
                        "total_written_bytes": 100,
                        "dead_snapshot_bytes": 20,
                        "created_unix_ms": 500,
                        "earliest_death_ms": 600,
                        "last_death_ms": 700,
                    }
                ],
            }
        )
        self.assertEqual(fl.families[0].earliest_death_ms, 600)

        lease = FamilySnapshotLease.from_dict(
            {
                "family_id": 3,
                "snapshot_id": "d/44",
                "pinned": True,
                "pin_count": 1,
                "lease_expires_ms": 0,
                "added_delta_bytes": 4096,
            }
        )
        self.assertTrue(lease.pinned)
        self.assertTrue(
            DropFamilySnapshotResponse.from_dict(
                {"dropped": True, "family_id": 3, "snapshot_id": "d/44"}
            ).dropped
        )
        self.assertIsNone(
            ClearBaseImageResponse.from_dict({"family_id": 3, "base_image": None}).base_image
        )

        prof = ProfileHint.from_dict(
            {
                "target_blob": "d/55",
                "workload_key": "api",
                "tenant_id": 9,
                "profile_blob_id": "d/66",
                "hot_set_hint_blob_id": "d/77",
                "generation": 2,
                "lease_expires_ms": 9999,
            }
        )
        self.assertEqual(prof.hot_set_hint_blob_id, "d/77")
        self.assertTrue(DeleteProfileResponse.from_dict({"removed": True}).removed)

        gc = GcReport.from_dict(
            {
                "mark_start_ms": 1,
                "root_count": 2,
                "marked_count": 3,
                "scanned_count": 4,
                "deleted_count": 5,
                "deleted_bytes": 6,
                "skipped_fresh_count": 7,
                "skipped_reserved_count": 8,
                "skipped_version_race_count": 9,
                "dangling_ref_count": 0,
            }
        )
        self.assertEqual(gc.deleted_bytes, 6)

        fgc = FamilyGcReport.from_dict(
            {
                "dead_families_purged": 1,
                "live_families_swept": 2,
                "blobs_deleted": 3,
                "bytes_deleted": 4,
                "blobs_condemned_to_staging": 5,
                "bytes_condemned_to_staging": 6,
                "metadata_bytes_read": 7,
                "index_blobs_read": 8,
                "max_reclaim_lag_ms": 9,
                "failed_families": [{"family_id": 10, "error": "boom"}],
            }
        )
        self.assertEqual(fgc.failed_families[0].family_id, 10)


class TestRegistryMockServer(unittest.TestCase):
    def setUp(self) -> None:
        self.requests: list[tuple[str, str, bytes, str | None]] = []
        self.responses: list[tuple[int, str, bytes]] = []
        recorded = self.requests
        queued = self.responses

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length) if length > 0 else b""
                recorded.append((self.command, self.path, body, self.headers.get("Authorization")))
                status, content_type, payload = queued.pop(0)
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)

            do_GET = _handle
            do_POST = _handle
            do_PUT = _handle
            do_DELETE = _handle

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        host, port = self.server.server_address
        self.url = f"http://{host}:{port}"

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)

    def _enqueue_json(self, status: int, payload: object) -> None:
        self.responses.append(
            (status, "application/json", json.dumps(payload).encode("utf-8"))
        )

    def test_all_endpoints_and_error_mapping(self) -> None:
        b1 = _blob_key(0x11)
        b2 = _blob_key(0x22)
        b3 = _blob_key(0x33)

        self.responses.append((200, "text/plain; charset=utf-8", b"ok\n"))
        self._enqueue_json(
            200,
            {
                "name": "img",
                "current_manifest": b1,
                "schema_epoch": 1,
                "pinned_manifests": [],
                "shape_class": 2,
                "min_build": "0.1.0",
            },
        )
        self._enqueue_json(
            200,
            {
                "name": "img",
                "schema_epoch": 1,
                "manifest": b1,
                "shape_class": 2,
                "min_build": "0.1.0",
            },
        )
        self._enqueue_json(200, {"retired": True, "name": "img", "schema_epoch": 1})
        self._enqueue_json(200, {"deleted": True, "name": "img"})
        self._enqueue_json(
            200,
            {
                "snapshot_id": "s1",
                "tenant_id": 5,
                "manifest": b1,
                "created_unix_ms": 100,
                "expires_unix_ms": 200,
            },
        )
        self._enqueue_json(200, {"deleted": True, "snapshot_id": "s1"})
        self._enqueue_json(200, {"family_id": 7, "base_image": b1})
        self._enqueue_json(200, {"count": 0, "families": []})
        self._enqueue_json(
            200,
            {
                "family_id": 7,
                "snapshot_id": b2,
                "pinned": True,
                "pin_count": 1,
                "lease_expires_ms": 0,
                "added_delta_bytes": 512,
            },
        )
        self._enqueue_json(200, {"dropped": True, "family_id": 7, "snapshot_id": b2})
        self._enqueue_json(200, {"family_id": 7, "base_image": None})
        self._enqueue_json(
            200,
            {
                "target_blob": b1,
                "workload_key": "web/app",
                "tenant_id": 9,
                "profile_blob_id": b2,
                "hot_set_hint_blob_id": b3,
                "generation": 2,
                "lease_expires_ms": 5000,
            },
        )
        self._enqueue_json(200, {"removed": True})
        self._enqueue_json(
            200,
            {
                "mark_start_ms": 1,
                "root_count": 0,
                "marked_count": 0,
                "scanned_count": 0,
                "deleted_count": 0,
                "deleted_bytes": 0,
                "skipped_fresh_count": 0,
                "skipped_reserved_count": 0,
                "skipped_version_race_count": 0,
                "dangling_ref_count": 0,
            },
        )
        self._enqueue_json(
            200,
            {
                "dead_families_purged": 0,
                "live_families_swept": 0,
                "blobs_deleted": 0,
                "bytes_deleted": 0,
                "blobs_condemned_to_staging": 0,
                "bytes_condemned_to_staging": 0,
                "metadata_bytes_read": 0,
                "index_blobs_read": 0,
                "max_reclaim_lag_ms": 0,
                "failed_families": [],
            },
        )
        self._enqueue_json(404, {"error": "not found"})
        self._enqueue_json(409, {"error": "base image in use"})
        self._enqueue_json(501, {"error": "not implemented"})

        with RegistryClient(self.url, api_key="secret-token") as reg:
            self.assertEqual(reg.healthz(), "ok")
            t = reg.publish_template("img", b1, schema_epoch=1, shape_class=2, min_build="0.1.0")
            self.assertEqual(t.name, "img")
            r = reg.resolve_template("img", 1)
            self.assertEqual(r.manifest, b1)
            self.assertTrue(reg.retire_template_epoch("img", 1).retired)
            self.assertTrue(reg.delete_template("img").deleted)
            s = reg.register_snapshot("s1", b1, tenant_id=5, created_unix_ms=100, expires_unix_ms=200)
            self.assertEqual(s.expires_unix_ms, 200)
            self.assertTrue(reg.delete_snapshot("s1").deleted)
            f = reg.create_family(base_image=b1)
            self.assertEqual(f.family_id, 7)
            self.assertEqual(reg.list_families().count, 0)
            lease = reg.register_family_snapshot(7, b2, pinned=True, added_delta_bytes=512)
            self.assertEqual(lease.added_delta_bytes, 512)
            self.assertTrue(reg.drop_family_snapshot(7, b2).dropped)
            self.assertIsNone(reg.clear_family_base_image(7).base_image)
            p = reg.put_profile(b1, "web/app", 9, b2, 60_000, hot_set_hint_blob_id=b3, generation=2)
            self.assertEqual(p.generation, 2)
            self.assertTrue(reg.delete_profile(b1, "web/app", 9).removed)
            self.assertEqual(reg.run_gc().mark_start_ms, 1)
            self.assertEqual(reg.run_family_gc().failed_families, ())

            with self.assertRaises(NotFoundError):
                reg.get_template("missing")
            with self.assertRaises(ApiError) as cm:
                reg.clear_family_base_image(7)
            self.assertEqual(cm.exception.status, 409)
            with self.assertRaises(UnsupportedOperationError):
                reg.run_gc()

        # Verify auth header and percent-encoding on family snapshot & profile routes.
        self.assertEqual(self.requests[0][3], "Bearer secret-token")
        drop_req = self.requests[10]
        self.assertEqual(drop_req[0], "DELETE")
        self.assertIn("d%2F", drop_req[1])
        del_prof_req = self.requests[13]
        self.assertEqual(del_prof_req[0], "DELETE")
        self.assertIn("workload_key=web%2Fapp", del_prof_req[1])


class TestRegistryLiveBinary(unittest.TestCase):
    @staticmethod
    def _find_registry_binary() -> Path | None:
        repo_root = Path(__file__).resolve().parents[2]
        for profile in ("debug", "release"):
            candidate = repo_root / "target" / profile / "rvisor-infra-registry"
            if candidate.is_file():
                return candidate
        return None

    def test_live_registry_end_to_end(self) -> None:
        binary = self._find_registry_binary()
        if binary is None:
            self.skipTest(
                "rvisor-infra-registry binary not built (run `cargo build --bin rvisor-infra-registry`)"
            )

        tmpdir = Path(tempfile.mkdtemp(prefix=f"rvisor-py-reg-{os.getpid()}-"))
        proc: subprocess.Popen[bytes] | None = None
        try:
            blob_dir = tmpdir / "blobs"
            state_dir = tmpdir / "state"
            addr_file = tmpdir / "registry.addr"
            blob_dir.mkdir(parents=True)
            state_dir.mkdir(parents=True)

            proc = subprocess.Popen(
                [
                    str(binary),
                    "--listen",
                    "127.0.0.1:0",
                    "--blob-dir",
                    str(blob_dir),
                    "--state-dir",
                    str(state_dir),
                    "--addr-file",
                    str(addr_file),
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

            deadline = time.monotonic() + 15.0
            addr = ""
            while time.monotonic() < deadline:
                if addr_file.is_file():
                    addr = addr_file.read_text(encoding="utf-8").strip()
                    if addr:
                        break
                if proc.poll() is not None:
                    self.fail(f"rvisor-infra-registry exited early with code {proc.returncode}")
                time.sleep(0.02)
            self.assertTrue(addr, "timed out waiting for rvisor-infra-registry addr file")

            def seed_blob(fill: int) -> str:
                key = _blob_key(fill)
                path = blob_dir / key
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(f"py-blob-{fill}".encode("utf-8"))
                return key

            def seed_index_blob(fill: int) -> str:
                key = "i/" + (f"{fill:02x}" * 32)
                path = blob_dir / key
                path.parent.mkdir(parents=True, exist_ok=True)
                # Minimal RVIX v1 WorkingSetList (kind=7) envelope with 0 refs and 0 flags.
                path.write_bytes(b"RVIX\x01\x00\x07\x00\x00\x00\x00\x00\x00\x00\x00\x00")
                return key

            b_t0 = seed_index_blob(0x11)
            b_t1 = seed_index_blob(0x22)
            b_t2 = seed_index_blob(0x2A)
            b_t_pin = seed_index_blob(0x2B)
            b_b1 = seed_index_blob(0x2C)
            b_b2 = seed_index_blob(0x2D)
            b_snap = seed_blob(0x33)
            b_base = seed_blob(0x44)
            b_fam = seed_blob(0x55)
            b_prof = seed_index_blob(0x66)

            with RegistryClient(f"http://{addr}") as reg:
                self.assertEqual(reg.healthz(), "ok")

                # Templates (including M8 U8 upgrade, pin, and epoch range resolution)
                t0 = reg.publish_template("py-img", b_t0, schema_epoch=1, shape_class=3, min_build="0.1.0")
                self.assertEqual(t0.current_manifest, b_t0)
                t1 = reg.upgrade_template("py-img", b_t1, schema_epoch=2, shape_class=3, min_build="0.2.0")
                self.assertEqual(len(t1.pinned_manifests), 1)
                t2 = reg.upgrade_template("py-img", b_t2, schema_epoch=4, shape_class=3, min_build="0.4.0")
                self.assertEqual(t2.current_manifest, b_t2)
                t_pin = reg.pin_template_manifest("py-img", b_t_pin, schema_epoch=3, shape_class=3, min_build="0.3.0")
                self.assertEqual(reg.get_template("py-img"), t_pin)
                self.assertEqual(reg.resolve_template("py-img", 1).manifest, b_t0)
                r_range = reg.resolve_template_epoch_range("py-img", 1, 3)
                self.assertEqual(r_range.schema_epoch, 3)
                self.assertEqual(r_range.manifest, b_t_pin)
                self.assertTrue(reg.retire_template_epoch("py-img", 1).retired)
                self.assertTrue(reg.delete_template("py-img").deleted)
                with self.assertRaises(NotFoundError):
                    reg.get_template("py-img")

                # Warden builds (M8 U6)
                bld1 = reg.register_build("v1", b_b1, 1, 2)
                self.assertTrue(bld1.active)
                bld2 = reg.register_build("v2", b_b2, 2, 4, active=False)
                self.assertFalse(bld2.active)
                self.assertEqual(reg.get_build("v2"), bld2)
                self.assertEqual(len(reg.list_builds().builds), 2)
                self.assertTrue(reg.set_build_active("v2", True).active)
                self.assertTrue(reg.delete_build("v1").deleted)
                with self.assertRaises(NotFoundError):
                    reg.get_build("v1")
                self.assertTrue(reg.delete_build("v2").deleted)

                # Snapshots
                snap = reg.register_snapshot("snap-py-1", b_snap, tenant_id=12)
                self.assertEqual(reg.get_snapshot("snap-py-1"), snap)
                self.assertTrue(reg.delete_snapshot("snap-py-1").deleted)
                with self.assertRaises(NotFoundError):
                    reg.get_snapshot("snap-py-1")

                # Families
                fam = reg.create_family(base_image=b_base)
                lease = reg.register_family_snapshot(fam.family_id, b_fam, pinned=True, added_delta_bytes=1024)
                self.assertTrue(lease.pinned)
                listed = reg.list_families()
                self.assertEqual(listed.count, 1)
                self.assertEqual(listed.families[0].live_snapshot_count, 1)
                self.assertTrue(reg.drop_family_snapshot(fam.family_id, b_fam).dropped)
                with self.assertRaises(ApiError) as cm:
                    reg.clear_family_base_image(fam.family_id)
                self.assertEqual(cm.exception.status, 409)
                (blob_dir / b_base).unlink()
                self.assertIsNone(reg.clear_family_base_image(fam.family_id).base_image)

                # Profiles
                hint = reg.put_profile(b_fam, "worker/v1", 77, b_prof, 60_000, generation=2)
                self.assertEqual(reg.get_profile(b_fam, "worker/v1", 77), hint)
                self.assertTrue(reg.delete_profile(b_fam, "worker/v1", 77).removed)
                with self.assertRaises(NotFoundError):
                    reg.get_profile(b_fam, "worker/v1", 77)

                # GC
                gc_rep = reg.run_gc()
                self.assertEqual(gc_rep.dangling_ref_count, 0)
                fgc_rep = reg.run_family_gc()
                self.assertEqual(fgc_rep.failed_families, ())
        finally:
            if proc is not None:
                proc.kill()
                proc.wait(timeout=5)
            shutil.rmtree(tmpdir, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
