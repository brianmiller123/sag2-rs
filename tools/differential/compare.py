"""Compare the reference and port surfaces row by row.

Only semantic rows are compared: the two sides link different SQLite builds,
so file bytes, page layout and `sqlite_master` text are out of scope.  Float
statistics are compared as raw `f64` bit patterns, matching Gate D
(`verify.rs` `compare_float_map`).
"""

from __future__ import annotations

from port import REJECTION_EXIT

CHUNK_FIELDS = (
    "id",
    "document_id",
    "source_id",
    "heading",
    "content",
    "spans",
    "title",
    "full_doc",
    "characters",
)

STATISTIC_SCALARS = ("total", "document_count", "source_statistics_complete")


def _display(value) -> str:
    text = repr(value)
    if len(text) > 400:
        text = f"{text[:400]}... ({len(text)} chars)"
    return text


def _family(item: str) -> str:
    """The minimization/report family: one per row field or per map key."""
    if item.startswith("chunks[") and "]." in item:
        return "chunks." + item.rsplit("].", 1)[1]
    return item


def _add(divergences: list[dict], item: str, expected, actual, query: str | None = None) -> None:
    divergence = {
        "item": item,
        "family": _family(item),
        "expected": _display(expected),
        "actual": _display(actual),
    }
    if query is not None:
        divergence["query"] = query
    divergences.append(divergence)


def _compare_map(divergences, path, expected: dict, actual: dict) -> None:
    for key in sorted(set(expected) | set(actual)):
        item = f"{path}[{key!r}]"
        if key not in actual:
            _add(divergences, item, expected[key], "<missing>")
        elif key not in expected:
            _add(divergences, item, "<missing>", actual[key])
        elif expected[key] != actual[key]:
            _add(divergences, item, expected[key], actual[key])


def compare(reference: dict, port: dict) -> list[dict]:
    """Every divergence between the two surfaces, in a stable order."""
    divergences: list[dict] = []

    if reference["signature"] != port["signature"]:
        _add(divergences, "metadata.signature", reference["signature"], port["signature"])

    ref_chunks, port_chunks = reference["chunks"], port["chunks"]
    if len(ref_chunks) != len(port_chunks):
        _add(divergences, "chunks.row_count", len(ref_chunks), len(port_chunks))
    for position, (ref, port_row) in enumerate(zip(ref_chunks, port_chunks)):
        for field in CHUNK_FIELDS:
            if ref[field] != port_row[field]:
                _add(divergences, f"chunks[{position}].{field}", ref[field], port_row[field])

    for item, key in (("documents.count", "documents"), ("freq_keys", "freq_keys")):
        if reference[key] != port[key]:
            _add(divergences, item, reference[key], port[key])

    ref_stats, port_stats = reference["statistics"], port["statistics"]
    for field in STATISTIC_SCALARS:
        if ref_stats[field] != port_stats[field]:
            _add(divergences, f"statistics.{field}", ref_stats[field], port_stats[field])
    if ref_stats["frequencies"] != port_stats["frequencies"]:
        _compare_map(divergences, "statistics.frequencies", ref_stats["frequencies"], port_stats["frequencies"])
    if ref_stats["title_phrases"] != port_stats["title_phrases"]:
        _add(divergences, "statistics.title_phrases", ref_stats["title_phrases"], port_stats["title_phrases"])
    if ref_stats["aliases"] != port_stats["aliases"]:
        _compare_map(divergences, "statistics.aliases", ref_stats["aliases"], port_stats["aliases"])
    if ref_stats["diversity_idf"] != port_stats["diversity_idf"]:
        _compare_map(divergences, "statistics.diversity_idf", ref_stats["diversity_idf"], port_stats["diversity_idf"])

    for query in reference["match_query"]:
        ref = reference["match_query"][query]
        port_value = port["match_query"][query]
        if ref == port_value:
            continue
        ref_error = "error" in ref
        port_error = "error" in port_value
        if ref_error and port_error:
            # Both sides refused the query.  The reference raises inside
            # `match_query`; the port must reach its own rejection (exit 3).
            # `port.expression` also reports a panic (101) and a usage error (2)
            # as `error`, so "both raised" alone would count a crash as
            # agreement.  The two error texts are not comparable.
            if port_value.get("returncode") == REJECTION_EXIT:
                continue
        _add(divergences, f"match_query[{query!r}]", ref, port_value, query=query)

    return divergences


def families(divergences: list[dict]) -> list[str]:
    """Distinct divergence families, first-appearance order."""
    seen: list[str] = []
    for divergence in divergences:
        if divergence["family"] not in seen:
            seen.append(divergence["family"])
    return seen


def counts_by_item(divergences: list[dict]) -> dict[str, int]:
    counts: dict[str, int] = {}
    for divergence in divergences:
        counts[divergence["family"]] = counts.get(divergence["family"], 0) + 1
    return counts
