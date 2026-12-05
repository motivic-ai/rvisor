"""Unit and mock-HTTP tests for JobGroup gang scheduling (#2901) and multi-region fallback (#2902)."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import unittest
from typing import Any

import rvisor
from rvisor import Client, Sandbox
from rvisor.groups import (
    DEFAULT_GROUP_MASTER_PORT,
    DeleteJobGroupResponse,
    GpuAffinitySpec,
    GpuInterconnectTier,
    GroupFateSharing,
    GroupLocality,
    GroupPlacementMode,
    JobGroup,
    JobGroupInfo,
    JobGroupListResponse,
    JobGroupMember,
    MAX_GROUP_WORLD_SIZE,
    group_master_addr,
    group_member_alias,
    group_rendezvous_env,
    is_valid_group_name,
    validate_group_id,
)
from rvisor.types import GpuConstraint, SandboxInfo, validate_regions


class _MockApiServer:
    def __init__(self, handler_fn: Any) -> None:
        self.captured: list[dict[str, Any]] = []
        outer = self

        class _Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw_body = self.rfile.read(length) if length > 0 else b""
                req = {
                    "method": self.command,
                    "path": self.path,
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    "body": json.loads(raw_body.decode("utf-8")) if raw_body else None,
                }
                outer.captured.append(req)
                status, payload = handler_fn(req)
                encoded = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

            def do_GET(self) -> None:
                self._handle()

            def do_POST(self) -> None:
                self._handle()

            def do_DELETE(self) -> None:
                self._handle()

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self.port = self._server.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=2)


def _sample_group_dict(group_id: str = "group-00000000000000000001") -> dict[str, Any]:
    return {
        "id": group_id,
        "name": "train-8x-h100",
        "state": "running",
        "world_size": 2,
        "placement": "gang",
        "locality": "same_az",
        "anti_affinity_host": True,
        "fate_sharing": "terminate_group",
        "gpu_affinity": {
            "min_interconnect": "nvlink",
            "require_same_az": True,
            "require_same_nvlink_fabric": False,
            "require_single_nvlink_island": True,
            "min_nvlink_links_per_gpu": 4,
        },
        "master_addr": "rank-0.train-8x-h100.mesh.rvisor.internal",
        "master_port": 29500,
        "placed_region": "us-west-2",
        "members": [
            {
                "rank": 0,
                "job_id": "job-0000000000000001",
                "alias": "rank-0",
                "state": "running",
                "worker_id": "worker-0000000000001",
                "region": "us-west-2",
            },
            {
                "rank": 1,
                "job_id": "job-0000000000000002",
                "alias": "rank-1",
                "state": "running",
                "worker_id": "worker-0000000000002",
                "region": "us-west-2",
            },
        ],
        "created_unix_ms": 1700000000000,
        "updated_unix_ms": 1700000000500,
    }


class TestJobGroupUnits(unittest.TestCase):
    def test_top_level_export_and_all_limit(self) -> None:
        self.assertIs(rvisor.JobGroup, JobGroup)
        self.assertLessEqual(len(rvisor.__all__), 32)

    def test_name_and_rendezvous_parity_with_rust(self) -> None:
        self.assertTrue(is_valid_group_name("a"))
        self.assertTrue(is_valid_group_name("train-8x-h100"))
        self.assertTrue(is_valid_group_name("a" * 63))
        for bad in ["", "-lead", "trail-", "Upper", "with_underscore", "a" * 64, "bad name"]:
            self.assertFalse(is_valid_group_name(bad), bad)

        gid = "group-00000000000000000001"
        self.assertEqual(validate_group_id(gid), gid)
        with self.assertRaises(ValueError):
            validate_group_id("job-0000000000000001")
        with self.assertRaises(ValueError):
            validate_group_id("group-short")

        self.assertEqual(group_member_alias(3), "rank-3")
        self.assertEqual(
            group_master_addr("train-8x-h100"),
            "rank-0.train-8x-h100.mesh.rvisor.internal",
        )
        env = group_rendezvous_env(gid, "train-8x-h100", 1, 8)
        self.assertEqual(
            env,
            {
                "RVISOR_GROUP_ID": gid,
                "RVISOR_RANK": "1",
                "RVISOR_WORLD_SIZE": "8",
                "RVISOR_MASTER_ADDR": "rank-0.train-8x-h100.mesh.rvisor.internal",
                "RVISOR_MASTER_PORT": str(DEFAULT_GROUP_MASTER_PORT),
            },
        )

    def test_gpu_affinity_and_dataclasses_validation(self) -> None:
        spec = GpuAffinitySpec(
            min_interconnect=GpuInterconnectTier.NVLINK,
            require_same_az=True,
            require_same_nvlink_fabric=False,
            require_single_nvlink_island=True,
            min_nvlink_links_per_gpu=4,
        )
        self.assertEqual(GpuAffinitySpec.from_dict(spec.to_dict()), spec)

        # require_same_nvlink_fabric with min_interconnect == none rejected.
        with self.assertRaises(ValueError):
            GpuAffinitySpec(
                min_interconnect=GpuInterconnectTier.NONE,
                require_same_nvlink_fabric=True,
            )

        info = JobGroupInfo.from_dict(_sample_group_dict())
        self.assertEqual(JobGroupInfo.from_dict(info.to_dict()), info)
        self.assertEqual(info.updated_unix_ms, 1700000000500)
        self.assertEqual(len(info.members), 2)
        self.assertIsInstance(info.members[0], JobGroupMember)
        self.assertEqual(info.members[0].alias, "rank-0")
        self.assertIn("alias", info.members[0].to_dict())
        self.assertNotIn("mesh_alias", info.members[0].to_dict())

        # Reject legacy `mesh_alias` without `alias`.
        with self.assertRaises(ValueError):
            JobGroupMember.from_dict(
                {
                    "rank": 0,
                    "job_id": "job-0000000000000001",
                    "state": "running",
                    "mesh_alias": "rank-0",
                }
            )

        lst = JobGroupListResponse.from_dict({"items": [_sample_group_dict()], "next_cursor": "cur2"})
        self.assertEqual(len(lst.items), 1)
        self.assertEqual(lst.next_cursor, "cur2")
        self.assertIn("items", lst.to_dict())
        self.assertNotIn("groups", lst.to_dict())
        with self.assertRaises(ValueError):
            JobGroupListResponse.from_dict({"groups": [_sample_group_dict()]})

        deleted = DeleteJobGroupResponse.from_dict(
            {"deleted": True, "id": "group-00000000000000000001"}
        )
        self.assertTrue(deleted.deleted)
        with self.assertRaises(ValueError):
            DeleteJobGroupResponse.from_dict({"deleted": True, "id": "bad-id"})

    def test_validate_regions_rejects_bad_inputs(self) -> None:
        self.assertEqual(
            validate_regions(["us-east-1", "us-west-2"]),
            ["us-east-1", "us-west-2"],
        )
        with self.assertRaises(ValueError):
            validate_regions("us-east-1")  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            validate_regions(["us-east-1", "us-east-1"])
        with self.assertRaises(ValueError):
            validate_regions(["us-east-1 "])
        with self.assertRaises(ValueError):
            validate_regions([f"region-{i}" for i in range(17)])


class TestJobGroupAndRegionsHttp(unittest.TestCase):
    def test_job_group_crud_and_handle(self) -> None:
        gid = "group-00000000000000000001"
        sample = _sample_group_dict(gid)

        def handler(req: dict[str, Any]) -> tuple[int, dict[str, Any]]:
            m, p = req["method"], req["path"]
            if m == "POST" and p == "/v1/job-groups":
                return 201, sample
            if m == "GET" and p == f"/v1/job-groups/{gid}":
                return 200, sample
            if m == "GET" and p.startswith("/v1/job-groups"):
                return 200, {"items": [sample], "next_cursor": "cur2"}
            if m == "DELETE" and p == f"/v1/job-groups/{gid}":
                return 200, {"deleted": True, "id": gid}
            return 404, {"error": "not_found"}

        srv = _MockApiServer(handler)
        try:
            client = Client(srv.base_url)
            group = JobGroup.create(
                "train-8x-h100",
                2,
                image="pytorch:2.5",
                placement="gang",
                locality="same_az",
                anti_affinity_host=True,
                fate_sharing="terminate_group",
                gpu=GpuConstraint(kind="h100", count=4),
                gpu_affinity=GpuAffinitySpec(
                    min_interconnect=GpuInterconnectTier.NVLINK,
                    require_same_az=True,
                    require_single_nvlink_island=True,
                    min_nvlink_links_per_gpu=4,
                ),
                regions=["us-east-1", "us-west-2"],
                region_fallback=True,
                command=["torchrun", "train.py"],
                vcpus=8.0,
                ram_mib=32768,
                tier="spot",
                idempotency_key="a" * 32,
                client=client,
            )
            self.assertEqual(group.id, gid)
            self.assertEqual(group.master_addr, "rank-0.train-8x-h100.mesh.rvisor.internal")
            self.assertEqual(group.placed_region, "us-west-2")
            self.assertEqual(len(group.members), 2)
            self.assertEqual(group.placement, GroupPlacementMode.GANG)
            self.assertEqual(group.locality, GroupLocality.SAME_AZ)
            self.assertEqual(group.fate_sharing, GroupFateSharing.TERMINATE_GROUP)

            fetched = JobGroup.from_id(gid, client=client)
            self.assertEqual(fetched.id, gid)
            refreshed = fetched.refresh()
            self.assertEqual(refreshed.id, gid)

            groups = JobGroup.list(client=client, limit=10)
            self.assertEqual(len(groups), 1)
            self.assertEqual(groups[0].id, gid)

            del_resp = group.delete()
            self.assertTrue(del_resp.deleted)
            self.assertEqual(del_resp.id, gid)

            # Verify flat top-level POST payload and Idempotency-Key header.
            post_req = srv.captured[0]
            self.assertEqual(post_req["headers"].get("idempotency-key"), "a" * 32)
            body = post_req["body"]
            self.assertNotIn("sandbox", body)
            self.assertEqual(body["name"], "train-8x-h100")
            self.assertEqual(body["image"], "pytorch:2.5")
            self.assertEqual(body["world_size"], 2)
            self.assertEqual(body["placement"], "gang")
            self.assertEqual(body["locality"], "same_az")
            self.assertTrue(body["anti_affinity_host"])
            self.assertEqual(body["gpu_affinity"]["min_interconnect"], "nvlink")
            self.assertEqual(body["regions"], ["us-east-1", "us-west-2"])
            self.assertTrue(body["region_fallback"])
            self.assertEqual(body["gpu"], {"kind": "h100", "count": 4})
            self.assertEqual(body["command"], ["torchrun", "train.py"])
            self.assertEqual(body["vcpus"], 8.0)
            self.assertEqual(body["ram_mib"], 32768)
            self.assertEqual(body["tier"], "spot")

            # Reject same_host + anti_affinity_host when world_size > 1 without hitting server.
            before = len(srv.captured)
            with self.assertRaises(ValueError):
                JobGroup.create(
                    "conflict",
                    2,
                    image="alpine",
                    locality="same_host",
                    anti_affinity_host=True,
                    client=client,
                )
            with self.assertRaises(ValueError):
                JobGroup.create(
                    "too-big",
                    MAX_GROUP_WORLD_SIZE + 1,
                    image="alpine",
                    client=client,
                )
            self.assertEqual(len(srv.captured), before)
        finally:
            srv.close()

    def test_sandbox_create_multi_region_fallback_parses_placed_region(self) -> None:
        def handler(req: dict[str, Any]) -> tuple[int, dict[str, Any]]:
            if req["method"] == "POST" and req["path"] == "/v1/sandboxes":
                return 201, {
                    "job_id": "job-0000000000000009",
                    "state": "running",
                    "region": "us-east-1",
                    "placed_region": "us-west-2",
                    "tier": "on-demand",
                }
            return 404, {"error": "not_found"}

        srv = _MockApiServer(handler)
        try:
            client = Client(srv.base_url)
            info = client.create_sandbox(
                image="alpine:3.20",
                regions=["us-east-1", "us-west-2"],
                region_fallback=True,
            )
            self.assertIsInstance(info, SandboxInfo)
            self.assertEqual(info.region, "us-east-1")
            self.assertEqual(info.placed_region, "us-west-2")

            sb = Sandbox.create(
                image="alpine:3.20",
                regions=["us-east-1", "us-west-2"],
                region_fallback=True,
                client=client,
            )
            self.assertEqual(sb.placed_region, "us-west-2")

            self.assertEqual(len(srv.captured), 2)
            for req in srv.captured:
                self.assertEqual(req["body"]["regions"], ["us-east-1", "us-west-2"])
                self.assertIs(req["body"]["region_fallback"], True)
        finally:
            srv.close()


if __name__ == "__main__":
    unittest.main()
