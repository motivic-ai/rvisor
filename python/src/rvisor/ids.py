"""Text form of a job id: ``job-`` and 16 lowercase Crockford base32 characters.

The 80 bits are the shard (16 bits) then the sequence (64 bits), most significant first, so
sorting the text sorts by (shard, sequence). Parsing is strict: one job has one spelling.
This mirrors ``rvisor-protocol``'s codec; both are checked against
``crates/rvisor-protocol/tests/data/id_text_vectors.txt``.
"""

from __future__ import annotations

JOB_ID_PREFIX = "job-"
JOB_ID_TEXT_LEN = 20
_OTHER_PREFIXES = {"worker-": "worker"}
_ALPHABET = "0123456789abcdefghjkmnpqrstvwxyz"
_DECODE = {c: i for i, c in enumerate(_ALPHABET)}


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
