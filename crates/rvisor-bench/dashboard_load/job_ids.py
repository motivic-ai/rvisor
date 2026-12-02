"""Text form of a job id for the dashboard load tools: `job-` and 16 base32 characters.

Mirror of `rvisor-protocol`'s codec, checked against
`crates/rvisor-protocol/tests/data/id_text_vectors.txt`.
"""

from __future__ import annotations

_PREFIX = "job-"
_TEXT_LEN = 20
_ALPHABET = "0123456789abcdefghjkmnpqrstvwxyz"
_DECODE = {c: i for i, c in enumerate(_ALPHABET)}


def format_job_id(shard: int, sequence: int) -> str:
    if not 0 <= shard < 1 << 16 or not 0 <= sequence < 1 << 64:
        raise ValueError("job id out of range")
    value = (shard << 64) | sequence
    return _PREFIX + "".join(_ALPHABET[(value >> (5 * i)) & 31] for i in range(15, -1, -1))


def parse_job_id(text: str) -> tuple[int, int]:
    """Return `(shard, sequence)`; `ValueError` for anything but the one spelling."""
    raw = text.encode("utf-8")
    if not text.startswith(_PREFIX) or len(raw) != _TEXT_LEN:
        raise ValueError("invalid job_id: expected `job-` and 16 characters")
    value = 0
    for byte in raw[len(_PREFIX):]:
        digit = _DECODE.get(chr(byte))
        if digit is None:
            raise ValueError("invalid job_id: character outside the id alphabet")
        value = (value << 5) | digit
    return value >> 64, value & ((1 << 64) - 1)
