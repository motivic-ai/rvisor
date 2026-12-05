"""Text forms of a job id and a worker id.

A job id is ``job-`` and 16 lowercase Crockford base32 characters. The 80 bits are the shard
(16 bits) then the sequence (64 bits), most significant first, so sorting the text sorts by
(shard, sequence). A worker id is ``worker-`` and 13 characters for the 64-bit number, most
significant first; 13 characters hold 65 bits, so the first is ``0`` to ``f``. Parsing is strict:
one id has one spelling. This mirrors ``rvisor-protocol``'s codec; both are checked against
``crates/rvisor-protocol/tests/data/id_text_vectors.txt``.
"""

from __future__ import annotations

JOB_ID_PREFIX = "job-"
JOB_ID_TEXT_LEN = 20
WORKER_ID_PREFIX = "worker-"
WORKER_ID_TEXT_LEN = 20
OPAQUE_ID_BODY_LEN = 20

ID_PREFIX_SNAP = "snap-"
ID_PREFIX_IMAGE = "image-"
ID_PREFIX_BUILD = "build-"
ID_PREFIX_BUILD_CTX = "build-ctx-"
ID_PREFIX_FUNC = "func-"
ID_PREFIX_WF = "wf-"
ID_PREFIX_WF_RUN = "wf-run-"
ID_PREFIX_CRON = "cron-"
ID_PREFIX_GROUP = "group-"
ID_PREFIX_TUNNEL = "tunnel-"
ID_PREFIX_CERT = "cert-"
ID_PREFIX_KEY = "key-"
ID_PREFIX_TOK = "tok-"
ID_PREFIX_WS = "ws-"
ID_PREFIX_ROUTER_TOK = "router-tok-"

_OTHER_PREFIXES = {"worker-": "worker"}
_ALPHABET = "0123456789abcdefghjkmnpqrstvwxyz"
_DECODE = {c: i for i, c in enumerate(_ALPHABET)}


def format_opaque_id_u64(prefix: str, value: int) -> str:
    """Format a u64 as `<prefix><20-char lowercase Crockford base32>`."""
    if isinstance(value, bool) or not isinstance(value, int) or not 0 <= value < (1 << 64):
        raise ValueError(f"opaque id value out of range for prefix {prefix!r}")
    return prefix + "".join(
        _ALPHABET[(value >> (5 * i)) & 31] for i in range(OPAQUE_ID_BODY_LEN - 1, -1, -1)
    )


def validate_opaque_id(prefix: str, text: str) -> str:
    """Validate `<prefix><20-char lowercase Crockford base32>` and return `text`."""
    if not isinstance(text, str):
        raise ValueError(f"expected a {prefix}... id string")
    if not text.startswith(prefix):
        raise ValueError(f'missing id prefix "{prefix}"')
    body = text[len(prefix) :]
    if len(body) != OPAQUE_ID_BODY_LEN:
        raise ValueError(
            f"invalid id length: expected {len(prefix) + OPAQUE_ID_BODY_LEN} bytes, got {len(text)}"
        )
    for idx, ch in enumerate(body):
        if ch not in _DECODE:
            raise ValueError(f"invalid id character at byte {len(prefix) + idx}")
    return text


def parse_opaque_id_u64(prefix: str, text: str) -> int:
    """Decode `<prefix><20-char lowercase Crockford base32>` into a u64."""
    validate_opaque_id(prefix, text)
    value = 0
    for ch in text[len(prefix) :]:
        value = (value << 5) | _DECODE[ch]
    if value >= (1 << 64):
        raise ValueError("id value overflows 64 bits")
    return value


def format_workspace_id(tenant_id: int) -> str:
    """Return the `ws-...` opaque workspace ID for `tenant_id`."""
    return format_opaque_id_u64(ID_PREFIX_WS, tenant_id)


def parse_workspace_id(text: str) -> int:
    """Decode a `ws-...` opaque workspace ID into its numeric `tenant_id`."""
    return parse_opaque_id_u64(ID_PREFIX_WS, text)


def format_job_id(shard: int, sequence: int) -> str:
    """Return the text form of the job id ``(shard, sequence)``."""
    if not 0 <= shard < 1 << 16:
        raise ValueError("job id shard out of range")
    if not 0 <= sequence < 1 << 64:
        raise ValueError("job id sequence out of range")
    value = (shard << 64) | sequence
    return JOB_ID_PREFIX + "".join(
        _ALPHABET[(value >> (5 * i)) & 31] for i in range(15, -1, -1)
    )


def parse_job_id(text: str) -> tuple[int, int]:
    """Return ``(shard, sequence)`` for a job id's text form, or raise ``ValueError``.

    The message never repeats the input.
    """
    if not isinstance(text, str):
        raise ValueError("job id must be a string")
    if not text.startswith(JOB_ID_PREFIX):
        for prefix, kind in _OTHER_PREFIXES.items():
            if text.startswith(prefix):
                raise ValueError(f"expected a job id (job-...), got a {kind} id")
        raise ValueError(f'missing id prefix "{JOB_ID_PREFIX}"')
    raw = text.encode("utf-8")
    if len(raw) != JOB_ID_TEXT_LEN:
        raise ValueError(
            f"invalid id length: expected {JOB_ID_TEXT_LEN} bytes, got {len(raw)}"
        )
    value = 0
    for index in range(len(JOB_ID_PREFIX), JOB_ID_TEXT_LEN):
        digit = _DECODE.get(chr(raw[index]))
        if digit is None:
            raise ValueError(f"invalid id character at byte {index}")
        value = (value << 5) | digit
    return value >> 64, value & ((1 << 64) - 1)


def format_worker_id(worker_id: int) -> str:
    """Return the text form of the worker id ``worker_id``."""
    if not 0 <= worker_id < 1 << 64:
        raise ValueError("worker id out of range")
    return WORKER_ID_PREFIX + "".join(
        _ALPHABET[(worker_id >> (5 * i)) & 31] for i in range(12, -1, -1)
    )


def parse_worker_id(text: str) -> int:
    """Return the number for a worker id's text form, or raise ``ValueError``.

    The message never repeats the input.
    """
    if not isinstance(text, str):
        raise ValueError("worker id must be a string")
    if not text.startswith(WORKER_ID_PREFIX):
        if text.startswith(JOB_ID_PREFIX):
            raise ValueError("expected a worker id (worker-...), got a job id")
        raise ValueError(f'missing id prefix "{WORKER_ID_PREFIX}"')
    raw = text.encode("utf-8")
    if len(raw) != WORKER_ID_TEXT_LEN:
        raise ValueError(
            f"invalid id length: expected {WORKER_ID_TEXT_LEN} bytes, got {len(raw)}"
        )
    value = 0
    for index in range(len(WORKER_ID_PREFIX), WORKER_ID_TEXT_LEN):
        digit = _DECODE.get(chr(raw[index]))
        if digit is None:
            raise ValueError(f"invalid id character at byte {index}")
        if index == len(WORKER_ID_PREFIX) and digit > 15:
            raise ValueError("worker id overflows 64 bits")
        value = (value << 5) | digit
    return value
