"""M3 tier: sb.snapshot(...), Sandbox(image=snap), sb.fork(), Sandbox.resume(...), delete."""

from __future__ import annotations

import os
import secrets

from harness import CaseResult, _http_request, _run_case, resolve_api_key, resolve_api_url, rvisor

def run_m3_tier(
    *, strict: bool, guest: rvisor.Image | None = None, ubuntu: bool = False
) -> list[CaseResult]:
    """`ubuntu`: the stack has the Ubuntu image, whose shell lets the fork case read the guest."""
    results: list[CaseResult] = []
    wait_ready = True if guest is not None else None

    def case_snapshot_and_create_from_snapshot() -> str:
        with rvisor.Sandbox(image=guest, wait_ready=wait_ready) as sb:
            snap = sb.snapshot(mode=rvisor.SnapshotMode.FORK)
            if not snap.snapshot_id or not snap.manifest_digest:
                raise AssertionError(f"invalid snapshot: {snap}")
            if snap.captured_parts is None:
                raise AssertionError(f"snapshot missing captured_parts: {snap}")
            with rvisor.Sandbox(image=snap, wait_ready=wait_ready) as clone:
                if clone.id == sb.id:
                    raise AssertionError(f"clone returned identical job_id: {clone.id}")
                return (
                    f"snapshot={snap.snapshot_id} (parts={snap.captured_parts}) "
                    f"-> clone={clone.id}"
                )

    def case_fork_sandbox() -> str:
        def marker(sb: rvisor.Sandbox, write: str | None = None) -> str:
            script = "cat /tmp/marker" if write is None else f"printf {write} > /tmp/marker"
            res = sb.exec("/bin/sh", "-c", script, timeout=10)
            if res.exit_code != 0:
                raise AssertionError(f"marker in {sb.id}: {res}")
            return res.stdout

        if ubuntu:
            start = rvisor.Sandbox(image="ubuntu", argv=["/bin/sleep", "120"], wait_ready=True)
        else:
            start = rvisor.Sandbox(image=guest, wait_ready=wait_ready)
        with start as parent:
            if ubuntu:
                marker(parent, "before-fork")
            request_id = rvisor.generate_request_id()
            child = parent.fork(
                tier=rvisor.JobTier.SPOT, request_id=request_id, wait_ready=True if ubuntu else wait_ready
            )
            try:
                if child.id == parent.id:
                    raise AssertionError("fork returned identical job_id")
                if child.info.tier != rvisor.JobTier.SPOT:
                    raise AssertionError(f"fork asked for spot, child is {child.info.tier}")
                retried = parent.fork(tier=rvisor.JobTier.SPOT, request_id=request_id)
                if retried.id != child.id:
                    raise AssertionError(f"retried fork made {retried.id}, the first made {child.id}")
                if not ubuntu:
                    return f"parent={parent.id} -> fork={child.id} (tier and retry checked)"
                # The child starts with the parent's files, and neither sees the other's writes.
                if (seen := marker(child)) != "before-fork":
                    raise AssertionError(f"child does not have the parent's file: {seen!r}")
                marker(child, "child")
                if (seen := marker(parent)) != "before-fork":
                    raise AssertionError(f"the child's write reached the parent: {seen!r}")
                marker(parent, "parent-later")
                if (seen := marker(child)) != "child":
                    raise AssertionError(f"the parent's write reached the child: {seen!r}")
                return f"parent={parent.id} -> fork={child.id} (tier, retry, contents, isolation)"
            finally:
                child.terminate()

    def case_stop_snapshot_and_resume() -> str:
        sb = rvisor.Sandbox(image=guest, wait_ready=wait_ready)
        job_id = sb.id

        def same_job(what: str, got: str) -> None:
            if got != job_id:
                raise AssertionError(f"{what} changed job_id: {got} != {job_id}")

        try:
            snap = sb.pause()
            if not snap.snapshot_id or not snap.manifest_digest:
                raise AssertionError(f"invalid stop snapshot: {snap}")
            status = sb.status()
            same_job("status", sb.id)
            if status.state != "stopped":
                raise AssertionError(
                    f"expected state='stopped' after stop snapshot, got {status.state!r}"
                )
            if status.last_snapshot != snap.manifest_digest:
                raise AssertionError(
                    f"expected last_snapshot={snap.manifest_digest!r}, got {status.last_snapshot!r}"
                )
            if sb.resume(wait_ready=True) is not sb or sb.state == "stopped":
                raise AssertionError(f"handle failed to resume in place: {sb!r}")
            same_job("resume by handle", sb.id)
            sb.pause()
            with rvisor.Client(os.environ.get("RVISOR_RPC_URL") or None) as client:
                resumed = rvisor.Sandbox.resume(job_id, client=client, wait_ready=True)
                same_job("resume by id", resumed.id)
                if resumed.state != "running":
                    raise AssertionError(f"resumed sandbox {resumed.id} is {resumed.state}")
                return (
                    f"stopped={job_id} (last_snapshot={snap.manifest_digest[:12]}...) "
                    f"-> resumed={resumed.id} (state={resumed.state})"
                )
        finally:
            with rvisor.Client() as cleanup:
                cleanup.terminate_sandbox(job_id)

    def case_terminate_is_final() -> str:
        """A terminated job is not started again under its id, by id or by handle (#2122),
        whether or not it was snapshotted while it ran. Such a snapshot starts a new job."""
        # Ids as create returned them: a handle's own id follows whatever a later read answers.
        started: list[str] = []
        client = rvisor.Client()
        expected_over = "rvrp" if os.environ.get("RVISOR_RPC_URL", "").strip() else "http"

        def create(image: rvisor.Image | rvisor.Snapshot | None, ready: bool | None) -> rvisor.Sandbox:
            request_id = rvisor.generate_request_id()
            try:
                sb = rvisor.Sandbox(image=image, request_id=request_id, wait_ready=ready)
            except Exception as create_error:
                try:
                    started.append(rvisor.Sandbox(image=image, request_id=request_id, wait_ready=False).id)
                except Exception as recovery_error:
                    raise AssertionError(
                        f"create {request_id} failed: {create_error}; recovery failed: {recovery_error}"
                    ) from recovery_error
                raise
            started.append(sb.id)
            return sb

        def terminate(job_id: str) -> rvisor.SandboxInfo:
            try:
                client.terminate_sandbox(job_id, grace_ms=0)
                final = client.wait_for_exit(job_id, timeout=10.0)
            except Exception as exc:
                raise AssertionError(f"could not terminate {job_id}: {exc}") from exc
            if final.job_id != job_id or final.state != "exited" or final.exit is None:
                raise AssertionError(f"expected {job_id} to have exited, got {final}")
            return final

        def lifecycle(info: rvisor.SandboxInfo) -> dict[str, object]:
            return {
                "job_id": info.job_id,
                "state": info.state,
                "exit": info.exit,
                "worker_id": info.worker_id,
                "attempt": info.attempt,
                "epoch": info.epoch,
                "last_snapshot": info.last_snapshot,
            }

        def refused(sb: rvisor.Sandbox, snapshotted: bool) -> list[str]:
            job_id = sb.id
            final = terminate(job_id)
            before = lifecycle(final)
            if (final.last_snapshot is not None) != snapshotted:
                raise AssertionError(f"last_snapshot of a job snapshotted={snapshotted}: {final}")
            ways = [
                ("by id", lambda: rvisor.Sandbox.resume(job_id, wait_ready=wait_ready)),
                ("by handle", lambda: sb.resume(wait_ready=wait_ready)),
            ]
            if snapshotted:
                ways.append((
                    "with its snapshot",
                    lambda: rvisor.Sandbox.resume(
                        job_id, manifest_digest=final.last_snapshot, wait_ready=wait_ready
                    ),
                ))
            refusals = []
            for how, resume in ways:
                try:
                    resumed = resume()
                except rvisor.ApiError as exc:
                    over = "rvrp" if exc.message.startswith("rvrp:") else "http"
                    code = "failed_precondition" if expected_over == "rvrp" else "resume_conflict"
                    if (over, exc.status, exc.code) != (expected_over, 409, code):
                        raise AssertionError(
                            f"resume {how} of {job_id}: expected 409/{code} over {expected_over}, "
                            f"got {exc.status}/{exc.code} over {over}"
                        ) from exc
                    refusals.append(f"{exc.status}/{exc.code} {over}")
                else:
                    started.append(resumed.id)
                    raise AssertionError(
                        f"a terminated job (snapshotted={snapshotted}) was resumed {how}: "
                        f"asked for {job_id}, got {resumed.id} in state {resumed.state}"
                    )
                after = lifecycle(client.get_sandbox(job_id))
                for field, value in before.items():
                    if after[field] != value:
                        raise AssertionError(
                            f"refused resume {how} changed {job_id} {field}: {value!r} -> {after[field]!r}"
                        )
            if len(refusals) != (3 if snapshotted else 2):
                raise AssertionError(f"incomplete resume coverage for {job_id}: {refusals}")
            return refusals

        case_error = None
        try:
            plain = create(guest, wait_ready)
            refusals = refused(plain, snapshotted=False)

            kept = create(guest, wait_ready)
            snap = kept.snapshot(mode=rvisor.SnapshotMode.FORK)
            refusals += refused(kept, snapshotted=True)
            clone = create(snap, True)
            if clone.id in (plain.id, kept.id):
                raise AssertionError(f"a clone of a terminated job's snapshot took its id: {clone.id}")
            if clone.state != "running":
                raise AssertionError(f"expected clone {clone.id} to be running, got {clone.state}")

            # Terminating a paused sandbox ends it too: what was resumable no longer is.
            paused = create(guest, wait_ready)
            paused.pause()
            refusals += refused(paused, snapshotted=True)
            return (
                f"terminated={plain.id},{kept.id},{paused.id}: {len(refusals)} resumes refused "
                f"({', '.join(sorted(set(refusals)))}); "
                f"the snapshot of {kept.id} starts {clone.id}"
            )
        except Exception as exc:
            case_error = exc
            raise
        finally:
            errors = []
            for job_id in dict.fromkeys(started):
                try:
                    terminate(job_id)
                except Exception as exc:
                    errors.append(str(exc))
            client.close()
            if errors:
                message = "cleanup failed: " + "; ".join(errors)
                if case_error is not None:
                    message = f"{type(case_error).__name__}: {case_error}; {message}"
                raise AssertionError(message)

    def case_delete_snapshot_lifecycle() -> str:
        with rvisor.Sandbox(image=guest, wait_ready=wait_ready) as sb:
            snap = sb.snapshot(mode=rvisor.SnapshotMode.FORK)
            with rvisor.Client.from_env() as client:
                deleted = client.delete_snapshot(snap.manifest_digest)
                if not deleted.deleted or deleted.manifest_digest != snap.manifest_digest:
                    raise AssertionError(f"unexpected delete_snapshot response: {deleted}")
                try:
                    client.delete_snapshot(snap.manifest_digest)
                except rvisor.NotFoundError as exc:
                    if exc.status != 404 or exc.code != "snapshot_not_found":
                        raise AssertionError(
                            f"repeat delete_snapshot expected 404/snapshot_not_found, got {exc.status}/{exc.code}"
                        ) from exc
                else:
                    raise AssertionError("repeat delete_snapshot unexpectedly succeeded")
            return f"deleted={snap.manifest_digest[:12]}..., repeat=404(snapshot_not_found)"

    for name, fn in [
        ("snapshot_and_create_from_snapshot", case_snapshot_and_create_from_snapshot),
        ("fork_sandbox", case_fork_sandbox),
        ("stop_snapshot_and_resume", case_stop_snapshot_and_resume),
        ("terminate_is_final", case_terminate_is_final),
        ("delete_snapshot_lifecycle", case_delete_snapshot_lifecycle),
    ]:
        results.append(_run_case("m3", name, fn, strict=strict))
    return results

