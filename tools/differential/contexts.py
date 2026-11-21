"""The multi-turn `context` cells of the differential (`plans/context-parity.md` §3-§5).

Both halves of the judge differential must be handed the *same* context object,
and CI must be able to replay it without the reference implementation.  This
module is the single definition of that matrix:

* [`build`] derives the eleven cells of `plans/context-parity.md` §4 from a
  context-free turn (`base`) of one query.  A cell's `context` is a plain dict
  in `agentic_sag2.py:73-85`'s shape, so `judge_reference` passes it straight to
  `search_sag2(context=...)` and `search-dump --context` reads the same bytes.
* [`chain_context`] is the one *real* chain of §4: turn 1's returned candidates
  become turn 2's `evidence` as the objects the caller kept, and turn 1's trace
  ids become its `search_history`/`previous_decisions`.  It is derived, never
  hand-written, so a stale golden cannot pretend to be a multi-turn run.
* [`check_branches`] is the non-vacuity guard of §5: every cell must be
  present, each cell's state must contain/exclude the keys its branch forces,
  two cells' states must differ, a duplicate id must merge with the current
  round's value, `heading` must be both present and absent, and a context
  evidence state must carry `previous_jev_score`.  The context-only shapes the
  caller can produce but a round-reduced matrix would miss — an empty evidence
  list under a non-empty history, a repeated id inside `context["evidence"]`, a
  present-but-empty `heading`, a context entry carrying `previous_jev_score`,
  more context entries than `candidate_k`, and `previous_decisions` values
  carried verbatim — are declared by branch flags and proved from the cell's
  own context, so a cell that stops carrying the shape is refused instead of
  credited with agreement.

A cell's state is read out of the record's `payloads` (one entry per judge hop;
see `judge_port`/`judge_reference`).  The records themselves are not built here:
the harness runs the search loop, this module only decides the inputs and
judges the observable branches.
"""

from __future__ import annotations

import json
from pathlib import Path

#: The cell configuration: the same pinned non-default set the judge stage's
#: `pinned` record uses (`candidate_k 7` keeps the final head below the DPP cap,
#: `seed_k 3` narrows the frontier, `expansion_term_limit 5` the expansion
#: list).  The golden's cell query retrieves few chunks, so the committed
#: records stay small while the loop still reaches three hops.
CONTEXT_CONFIG = {"candidate_k": 7, "seed_k": 3, "expansion_term_limit": 5}

#: The hop whose state carries the merged-evidence branch.
MERGE_HOP = 1

#: The golden's cell query: `内存 安全 所有权 借用` reaches three hops on the
#: committed corpus and its hop-1 retrieval includes a headed Markdown chunk,
#: so both `candidate_heading` cases occur.  The harness picks the first
#: suitable query of its own set; the golden pins this one so the selector
#: block is a constant.
GOLDEN_QID = "q0"

#: The markers the `unicode` cell's state must carry verbatim: CJK, an astral
#: character, a double quote and a backslash.
UNICODE_MARKERS = ("内存", "😀", '"', "\\")

#: `sag2.py:835-838`, the note the history branch stamps.
HISTORY_NOTE = (
    "Earlier decisions are tentative search reasoning. Ground facts in the "
    "source passages; evaluate each candidate against the complete original "
    "question."
)

_MISSING = object()

#: The `chunks` columns a returned candidate carries: `sag2.py`'s `retrieve`
#: selects `SELECT *` and hands the row to the caller, so an `evidence` object
#: built from these is the caller's object (`agentic_sag2.py:83` stores the
#: returned candidates verbatim).  `heading` is always present, even when it is
#: the empty string, and `full_doc`/`spans`/`characters`/`source_id` are the
#: keys a port could start validating by mistake.
CHUNK_COLUMNS = (
    "id",
    "document_id",
    "title",
    "heading",
    "content",
    "full_doc",
    "spans",
    "characters",
    "source_id",
)


def lookup_from_index(path: Path):
    """A `chunk_id -> row` reader over every [`CHUNK_COLUMNS`] column.

    The differential's evidence objects are the chunks the turn actually
    returned; a record only names their ids, so the row comes from the index
    both sides read.  `ci_check.py` uses the port's freshly built index, the
    harness uses the reference one.
    """
    import sqlite3

    db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    try:
        rows = {
            row[0]: dict(zip(CHUNK_COLUMNS, row))
            for row in db.execute(f"SELECT {', '.join(CHUNK_COLUMNS)} FROM chunks")
        }
    finally:
        db.close()

    def lookup(chunk_id: int) -> dict:
        row = rows.get(chunk_id)
        if row is None:
            raise KeyError(f"chunk {chunk_id} is not in the index")
        return dict(row)

    # The context-only evidence entries of `merge-heading` are chunks the
    # current round never retrieved, so they need an index-wide scan.
    lookup.ids = tuple(sorted(rows))
    lookup.heading = lambda chunk_id: rows[chunk_id]["heading"]
    return lookup


def _judge_records(record: dict) -> dict[int, dict]:
    return {
        entry["record"]["hop"]: entry["record"]
        for entry in record.get("trace") or []
        if entry.get("kind") == "judge"
    }


def _retrieval_records(record: dict) -> dict[int, dict]:
    return {
        entry["record"]["hop"]: entry["record"]
        for entry in record.get("trace") or []
        if entry.get("kind") == "retrieval"
    }


def _evidence(evidence_id: int, lookup, *, title=None, content=None, heading=_MISSING):
    """One full candidate object, its state-visible fields overridable."""
    row = lookup(evidence_id)
    entry = {
        "id": row["id"],
        "document_id": row["document_id"],
        "title": row["title"] if title is None else title,
        "content": row["content"] if content is None else content,
    }
    resolved = row["heading"] if heading is _MISSING else heading
    if resolved:
        entry["heading"] = resolved
    return entry


def _history(query: str, record: dict) -> list[dict]:
    """`search_history` from turn 1's hop-0 retrieval (`agentic_sag2.py:74`)."""
    retrieval = _retrieval_records(record).get(0) or {"candidate_ids": []}
    return [
        {
            "call": 1,
            "query": query,
            "top20_ids": list(retrieval["candidate_ids"][:20]),
        }
    ]


def _decisions(query: str, record: dict, lookup) -> list[dict]:
    """`previous_decisions` in the shape `agentic_sag2.py:73-85` sends."""
    candidates = [entry["id"] for entry in record.get("candidates") or []]
    if candidates:
        first = lookup(candidates[0])
        subject = first["title"]
        evidence_ids = [candidates[0]]
    else:
        subject = query
        evidence_ids = []
    return [
        {
            "action": "search",
            "query": query,
            "confirmed_relations": [
                {
                    "subject": subject,
                    "relation": "mentions",
                    "object": "the original question",
                    "evidence_ids": evidence_ids,
                }
            ],
            "unresolved_relations": [
                "Which retrieved passage connects the two claims?"
            ],
        }
    ]


def _base_context(query: str, record: dict, lookup) -> dict:
    return {
        "original_question": query,
        "search_history": _history(query, record),
        "previous_decisions": _decisions(query, record, lookup),
    }


def _unique(ids):
    seen = set()
    out = []
    for chunk_id in ids:
        if chunk_id not in seen:
            seen.add(chunk_id)
            out.append(chunk_id)
    return out


def build(base: dict, lookup, query: str) -> list[dict]:
    """The context matrix for one query, derived from its context-free turn.

    `base` is a record (the same shape `judge_reference._record` returns) run
    with [`CONTEXT_CONFIG`] at `max_hops = 2` and no context.  Everything the
    cells need is read from it and from `lookup`, so the cells are a pure
    function of the query, the index and the reference's own output.

    The merge cells use [`MERGE_HOP`]'s evidence ids: the base run at hop 1 and
    the merge runs at hop 1 retrieve identically (the context never touches
    retrieval), so the overlap is guaranteed rather than hoped for.
    """
    judges = _judge_records(base)
    if 0 not in judges:
        raise ValueError(f"{query!r}: the base run never reached hop 0")
    hop_one_ids = _unique(list((judges.get(MERGE_HOP) or {}).get("evidence_ids", [])))
    if not hop_one_ids:
        raise ValueError(
            f"{query!r}: the base run has no hop-{MERGE_HOP} evidence to merge against"
        )
    hop_zero = list(judges[0].get("evidence_ids") or [])
    pool_ids = _unique(
        [
            entry["id"]
            for entry in base.get("candidates") or []
        ]
        + hop_one_ids
    )
    if not hop_zero:
        hop_zero = pool_ids[:2]
    if not hop_zero:
        raise ValueError(f"{query!r}: the base run returned no candidate for the evidence")

    # --- empty history: evidence is present but the history branch is off.
    empty_history = {
        "original_question": f"{query} — 上一轮的问题",
        "search_history": [],
        "evidence": [_evidence(chunk_id, lookup) for chunk_id in hop_zero[:2]],
        "previous_decisions": [],
    }

    # --- merge: a reversed overlap with the current round, current values win.
    overlap = list(reversed(hop_one_ids))
    modified = {
        chunk_id: (
            f"context-{index} {lookup(chunk_id)['title']}",
            f"context passage {index} for {query}",
        )
        for index, chunk_id in enumerate(overlap)
    }
    merge_plain = {
        **_base_context(query, base, lookup),
        "evidence": [
            _evidence(
                chunk_id,
                lookup,
                title=modified[chunk_id][0],
                content=modified[chunk_id][1],
                heading="",
            )
            for chunk_id in overlap
        ],
    }
    # `merge-heading`: the same overlap plus two context-only entries, one
    # chunk with a heading and one without.  The overlap's own headings come
    # from the current round; the context-only entries render from the context,
    # so both `candidate_heading` cases exist whatever the round retrieved.
    headed = _context_only(lookup, hop_one_ids, heading=True, query=query)
    bare = _context_only(lookup, hop_one_ids, heading=False, query=query)
    heading_evidence = [
        _evidence(
            chunk_id,
            lookup,
            title=modified[chunk_id][0],
            content=modified[chunk_id][1],
            heading="Ctx 段落标题",
        )
        for chunk_id in overlap
    ]
    heading_evidence.extend(
        [
            _evidence(
                headed,
                lookup,
                title="context-only 标题",
                content="context-only 正文",
            ),
            _evidence(
                bare,
                lookup,
                title="context-only 无标题",
                content="context-only 无标题正文",
                heading="",
            ),
        ]
    )
    merge_heading = {
        **_base_context(query, base, lookup),
        "evidence": heading_evidence,
    }
    history_context = {
        **_base_context(query, base, lookup),
        "evidence": [
            _evidence(chunk_id, lookup, heading="")
            for chunk_id in overlap
        ],
    }

    # --- history-empty-evidence: the history branch with no context evidence.
    #
    # The branch keys come from `search_history`, not from `evidence`
    # (`sag2.py:836`), so an empty evidence list must still open it, and the
    # merged list is then exactly the current round's evidence — a port that
    # gated the branch on a non-empty evidence list would lose every history
    # key here.
    history_empty_evidence = {
        **_base_context(query, base, lookup),
        "evidence": [],
    }

    # --- context-shapes: the shapes only the real caller produces.
    #
    # One cell carries every intra-context shape the branch logic keeps: a
    # repeated id (first position, last value), a `heading` key that is present
    # but empty, a context entry with `previous_jev_score` (the merge drops
    # it), more entries than `candidate_k` (neither side truncates context
    # evidence), and `previous_decisions` values the state carries verbatim
    # (`null`, booleans, floats, astral text and the U+0085/U+2028/U+2029 code
    # points `compact_json` leaves literal — the reader's row split must
    # survive them).
    excluded: set[int] = set()
    for record in _retrieval_records(base).values():
        excluded.update(record.get("candidate_ids") or [])
    for record in _judge_records(base).values():
        excluded.update(record.get("evidence_ids") or [])
    excluded.update(entry["id"] for entry in base.get("candidates") or [])
    shapes = _context_only_ids(lookup, excluded, 9)
    duplicate, scored, bare = shapes[0], shapes[1], shapes[2]
    shape_evidence = [
        _evidence(
            duplicate,
            lookup,
            title="context dup first",
            content="重复第一条",
        ),
        _evidence(
            scored,
            lookup,
            title="context scored",
            content="带评分的第一轮对象",
        ),
        _evidence(bare, lookup, title="context 空标题", content="空标题正文"),
    ]
    # A present-but-empty heading: both sides must omit the key.
    shape_evidence[2]["heading"] = ""
    # A context entry that carries the hop-2 attach: the merge must drop it.
    shape_evidence[1]["previous_jev_score"] = 0.25
    for position, chunk_id in enumerate(shapes[3:]):
        shape_evidence.append(
            _evidence(
                chunk_id,
                lookup,
                title=f"context 形状 {position}",
                content=f"形状正文 {position}",
            )
        )
    # The repeated id, last value: the merged entry keeps position 0's slot and
    # this object's title.
    shape_evidence.append(
        _evidence(duplicate, lookup, title="context dup second", content="重复第二条")
    )
    shape_decisions = [
        {
            "action": "search",
            "query": query,
            "confirmed_relations": [],
            "unresolved_relations": [],
            "score": 0.5,
            "rank": 3,
            "reviewed": True,
            "missing": None,
            "zero": -0.0,
            "tiny": 1e-07,
            "huge": 1e300,
            "name": 'astral 𝐀𐐀😀 "q" \\ back \u0085 next \u2028 para \u2029 end',
            "nested": {"z": None, "a": [True, 1.5, "内存"], "": "empty-key"},
            "list": [None, "😀", 4],
        }
    ]
    shapes_context = {
        "original_question": query,
        "search_history": _history(query, base),
        "previous_decisions": shape_decisions,
        "evidence": shape_evidence,
    }

    # --- unicode: the state must carry the four marker classes verbatim.
    unicode_question = '哪个 𝐀𝐁𝐂 与 "引用" 的 反斜杠 \\ 以及 😀 内存 相关？'
    unicode_context = {
        "original_question": unicode_question,
        "search_history": _history(query, base),
        "previous_decisions": _decisions(query, base, lookup),
        "evidence": [
            _evidence(
                chunk_id,
                lookup,
                title=f'context "标题" 𝐀𝐁𝐂 😀 {index}',
                content=f'context 正文 \\ 反斜杠 "quote" 😀 内存 {index}',
                heading="",
            )
            for index, chunk_id in enumerate(overlap[:2])
        ],
    }

    # `candidate_heading` must appear and be absent at least once among the
    # questions; the pool is every retrieval candidate across the hops.
    retrieved = [
        chunk_id
        for record in _retrieval_records(base).values()
        for chunk_id in record.get("candidate_ids") or []
    ]
    flags = [bool(lookup.heading(chunk_id)) for chunk_id in retrieved]
    if not any(flags) or all(flags):
        raise ValueError(
            f"{query!r}: the retrieval pool does not carry both heading cases "
            f"({sum(1 for flag in flags if flag)}/{len(flags)} headed)"
        )

    contexts_by_name = {
        "none": None,
        "empty-history": empty_history,
        "empty-history-score": empty_history,
        "merge": merge_plain,
        "merge-heading": merge_heading,
        "history": history_context,
        "hop2-score-note": history_context,
        "history-empty-evidence": history_empty_evidence,
        "context-shapes": shapes_context,
        "unicode": unicode_context,
        "chain": chain_context(base, lookup, query),
    }
    cells = []
    for spec in specs():
        branch = dict(spec["branch"])
        if spec["name"] == "merge":
            branch["merge"] = {
                "hop": MERGE_HOP,
                "passage_ids": overlap,
                "context_titles": {
                    chunk_id: modified[chunk_id][0] for chunk_id in overlap
                },
            }
        cells.append(
            {
                "name": spec["name"],
                "qid": base["qid"],
                "max_hops": spec["max_hops"],
                "branch": branch,
                "context": contexts_by_name[spec["name"]],
            }
        )
    return cells


def cell_names() -> tuple[str, ...]:
    """The matrix's cell names, in order (`plans/context-parity.md` §4)."""
    return tuple(spec["name"] for spec in specs())


def specs() -> list[dict]:
    """The matrix's static shape: names, hop counts and branch expectations.

    Data-free on purpose: the manifest's `context` selector and `ci_check.py`
    both build the expected block from this function, so a cell added, dropped
    or re-specified is caught before any record is compared.
    """
    return [
        {
            "name": "none",
            "max_hops": 2,
            "branch": {"requires": [], "excludes": [], "heading": None},
        },
        {
            "name": "empty-history",
            "max_hops": 0,
            "branch": {
                "requires": ["original_question", "previously_retrieved_evidence"],
                # The history branch would add these; it must not run.
                "excludes": [
                    "current_search_query",
                    "retrieval_history",
                    "previous_decisions",
                    "history_note",
                ],
                "heading": "absent",
                "original_question_differs": True,
            },
        },
        {
            "name": "empty-history-score",
            "max_hops": 2,
            "branch": {
                "requires": ["original_question", "previously_retrieved_evidence"],
                "final_requires": ["evidence_score_note"],
                "excludes": ["current_search_query", "history_note"],
                "previous_jev_scores": True,
            },
        },
        {
            "name": "merge",
            "max_hops": MERGE_HOP,
            "branch": {
                "requires": [
                    "original_question",
                    "previously_retrieved_evidence",
                    "current_search_query",
                    "retrieval_history",
                    "previous_decisions",
                    "history_note",
                ],
                "excludes": [],
                "merge": {"hop": MERGE_HOP},
            },
        },
        {
            "name": "merge-heading",
            "max_hops": MERGE_HOP,
            "branch": {
                "requires": ["current_search_query", "history_note"],
                "excludes": [],
                "heading": "mixed",
            },
        },
        {
            "name": "history",
            "max_hops": MERGE_HOP,
            "branch": {
                "requires": [
                    "current_search_query",
                    "retrieval_history",
                    "previous_decisions",
                    "history_note",
                ],
                "excludes": [],
                "history_note": HISTORY_NOTE,
            },
        },
        {
            "name": "hop2-score-note",
            "max_hops": 2,
            "branch": {
                "requires": [
                    "current_search_query",
                    "retrieval_history",
                    "previous_decisions",
                    "history_note",
                ],
                "final_requires": ["evidence_score_note"],
                "excludes": [],
                # The history branch renders `previously_retrieved_evidence`
                # from the merged context entries (no previous score); the
                # hop-2 attach is compared where it exists, in the record's
                # evidence list.
                "record_previous_jev_scores": True,
            },
        },
        {
            "name": "history-empty-evidence",
            "max_hops": 1,
            "branch": {
                # `search_history` alone opens the branch, so every history key
                # must appear even though the context evidence list is empty.
                "requires": [
                    "original_question",
                    "previously_retrieved_evidence",
                    "current_search_query",
                    "retrieval_history",
                    "previous_decisions",
                    "history_note",
                ],
                "excludes": [],
                "context_evidence": "empty",
                # With no context evidence the merged list is the current
                # round's evidence, in its order (non-empty from hop 1 on).
                "merged_equals_round": True,
            },
        },
        {
            "name": "context-shapes",
            "max_hops": 0,
            "branch": {
                "requires": [
                    "original_question",
                    "previously_retrieved_evidence",
                    "current_search_query",
                    "retrieval_history",
                    "previous_decisions",
                    "history_note",
                ],
                "excludes": [],
                "context_evidence": "over-candidate-k",
                "context_duplicate": True,
                "context_heading_empty": True,
                "context_previous_score": True,
                "decisions_verbatim": True,
            },
        },
        {
            "name": "unicode",
            "max_hops": 0,
            "branch": {
                "requires": ["original_question", "previously_retrieved_evidence"],
                "excludes": [],
                "heading": "absent",
                "markers": list(UNICODE_MARKERS),
            },
        },
        {
            "name": "chain",
            "max_hops": MERGE_HOP,
            "branch": {
                "requires": [
                    "original_question",
                    "previously_retrieved_evidence",
                    "current_search_query",
                    "retrieval_history",
                    "previous_decisions",
                    "history_note",
                ],
                "excludes": [],
                "heading": None,
                "turn1": "none",
            },
        },
    ]


def _context_only(lookup, exclude, *, heading: bool, query: str) -> int:
    """The first index chunk outside `exclude` whose heading presence matches."""
    for chunk_id in lookup.ids:
        if chunk_id in exclude:
            continue
        if bool(lookup.heading(chunk_id)) is heading:
            return chunk_id
    raise ValueError(
        f"{query!r}: the index has no chunk outside the round's evidence that "
        f"{'carries' if heading else 'omits'} a heading"
    )


def _context_only_ids(lookup, exclude, count: int) -> list[int]:
    """The first `count` index chunks outside `exclude`, in id order."""
    ids = [chunk_id for chunk_id in lookup.ids if chunk_id not in exclude][:count]
    if len(ids) < count:
        raise ValueError(
            f"the index holds {len(ids)} chunk(s) outside the round's evidence, "
            f"the context shapes need {count}"
        )
    return ids


def _returned_candidate(entry: dict, lookup) -> dict:
    """One turn-1 candidate exactly as the caller's `evidence` dict holds it.

    `agentic_sag2.py:83` stores `search_sag2`'s returned candidates verbatim,
    so the object carries every [`CHUNK_COLUMNS`] column plus the loop's
    `hop`/`fusion_score`/`jev_score`.  The BM25 `score` is the one returned
    field the differential record does not keep (it is not part of the compared
    surface), so it is the one key omitted here; every key the judge state
    reads is the real one, including a `heading` key whose value is `""`.
    """
    row = lookup(entry["id"])
    return {
        **{column: row[column] for column in CHUNK_COLUMNS},
        "hop": entry["hop"],
        "fusion_score": entry["fusion_score"],
        "jev_score": entry["jev_score"],
    }


def chain_context(base: dict, lookup, query: str) -> dict:
    """Turn 2's context built from turn 1's returned candidates (`§4` chain).

    `evidence` is turn 1's final candidate list in rank order, each object the
    candidate `search_sag2` returned (`agentic_sag2.py:83` keeps those objects
    as they are); `search_history` is turn 1's hop-0 retrieval, and
    `previous_decisions` cites a candidate by id — the shape
    `agentic_sag2.py:73-85` sends.
    """
    candidates = base.get("candidates") or []
    if not candidates:
        raise ValueError(f"{query!r}: the chain's turn 1 returned no candidate")
    return {
        "original_question": query,
        "search_history": _history(query, base),
        "previous_decisions": _decisions(query, base, lookup),
        "evidence": [_returned_candidate(entry, lookup) for entry in candidates],
    }


def selector_cells(cells: list[dict] | None = None) -> list[dict]:
    """The cell matrix without its data-dependent parts, for the manifest.

    A cell's `max_hops` and the branch it must exercise are properties of the
    plan, not of the corpus; the concrete evidence ids are not.  `ci_check.py`
    rebuilds this block from the module and refuses a manifest that differs,
    so a dropped or altered cell is exit 3.
    """
    selected = []
    for cell in specs() if cells is None else cells:
        branch = {
            key: value
            for key, value in (cell.get("branch") or {}).items()
            if key != "merge"
        }
        if "merge" in (cell.get("branch") or {}):
            branch["merge"] = {"hop": MERGE_HOP}
        selected.append(
            {
                "name": cell["name"],
                "max_hops": cell["max_hops"],
                "branch": branch,
            }
        )
    return selected


# --------------------------------------------------------------------------
# Non-vacuity


class BranchError(RuntimeError):
    """The committed cell matrix no longer exercises the branches it claims."""


def _state(record: dict, hop: int) -> dict:
    payloads = record.get("payloads") or []
    if hop >= len(payloads):
        raise BranchError(
            f"{record.get('qid')}: no payload for hop {hop} "
            f"(payloads: {len(payloads)})"
        )
    state = payloads[hop].get("state")
    if not isinstance(state, str):
        raise BranchError(f"{record.get('qid')}: hop {hop}'s state is not a string")
    try:
        return json.loads(state)
    except json.JSONDecodeError as error:  # pragma: no cover - the port writes it
        raise BranchError(f"{record.get('qid')}: hop {hop}'s state is not JSON: {error}")


def _context_evidence_has_previous(state: dict) -> bool:
    entries = state.get("previously_retrieved_evidence") or []
    return any(
        isinstance(entry, dict) and entry.get("previous_jev_score") is not None
        for entry in entries
    )


def _question_headings(record: dict):
    flags = []
    for payload in record.get("payloads") or []:
        flags.extend(bool(flag) for flag in payload.get("heading") or [])
    return flags


def _state_headings(record: dict):
    """`heading` presence on each `previously_retrieved_evidence` entry."""
    flags = []
    for hop in range(len(record.get("payloads") or [])):
        state = _state(record, hop)
        entries = state.get("previously_retrieved_evidence") or []
        flags.extend(
            bool(entry.get("heading")) for entry in entries if isinstance(entry, dict)
        )
    return flags


def check_branches(cells: list[dict], records: dict[str, dict]) -> dict:
    """Assert every `plans/context-parity.md` §5 guard; return measured facts.

    Raises [`BranchError`] with every problem named, so a run or a checker
    refuses a matrix that stopped exercising a branch instead of crediting it
    with agreement.
    """
    problems: list[str] = []
    names = [cell["name"] for cell in cells]
    if names != list(cell_names()):
        problems.append(f"cells are {names}, expected {list(cell_names())}")
    if set(records) != set(cell_names()):
        problems.append(
            f"records cover {sorted(records)}, expected {sorted(cell_names())}"
        )
    states: dict[str, str] = {}
    measured = {
        "cells": len(cells),
        "states": 0,
        "merge_hops": [],
        "heading_present": 0,
        "heading_absent": 0,
        "question_heading_present": 0,
        "question_heading_absent": 0,
        "previous_jev_score_states": 0,
    }
    for cell in cells:
        name = cell["name"]
        record = records.get(name)
        if record is None:
            continue
        if record.get("error"):
            problems.append(f"cell {name!r} failed: {record['error']}")
            continue
        branch = cell.get("branch") or {}
        payloads = record.get("payloads") or []
        if cell["context"] is None:
            if payloads:
                problems.append(f"cell {name!r} has no context but recorded payloads")
            continue
        if not payloads:
            problems.append(f"cell {name!r} recorded no payload")
            continue
        cell_states: list[dict] = []
        for hop in range(len(payloads)):
            state = _state(record, hop)
            cell_states.append(state)
            states[f"{name}@{hop}"] = payloads[hop]["state"]
            last = hop == len(payloads) - 1
            required = list(branch.get("requires") or [])
            if last:
                required += list(branch.get("final_requires") or [])
            missing = [key for key in required if key not in state]
            if missing:
                problems.append(f"cell {name!r} hop {hop} is missing {missing}")
            present = [key for key in branch.get("excludes") or [] if key in state]
            if present:
                problems.append(f"cell {name!r} hop {hop} carries {present}")
            if branch.get("history_note") is not None and state.get("history_note") != branch["history_note"]:
                problems.append(f"cell {name!r} hop {hop} has another history_note")
            if branch.get("previous_jev_scores") and last:
                if not _context_evidence_has_previous(state):
                    problems.append(
                        f"cell {name!r} hop {hop} carries no previous_jev_score in "
                        "its evidence"
                    )
                measured["previous_jev_score_states"] += int(
                    _context_evidence_has_previous(state)
                )
            if branch.get("record_previous_jev_scores") and last:
                evidence = (record.get("evidence") or [])
                hop_evidence = evidence[hop] if hop < len(evidence) else []
                if not hop_evidence or any(
                    entry.get("previous_jev_score") is None for entry in hop_evidence
                ):
                    problems.append(
                        f"cell {name!r} hop {hop} has no transferred "
                        "previous_jev_score in its evidence records"
                    )
                measured["evidence_previous_scores"] = (
                    measured.get("evidence_previous_scores", 0) + 1
                )
            markers = branch.get("markers") or []
            absent = [marker for marker in markers if marker not in payloads[hop]["state"]]
            if absent:
                problems.append(f"cell {name!r} hop {hop} lost the markers {absent}")
            merge = branch.get("merge")
            if merge and hop == merge["hop"]:
                problems.extend(_check_merge(record, state, merge, measured))
        problems.extend(
            _check_context_shapes(cell, record, cell_states, measured)
        )
        if branch.get("original_question_differs"):
            state = _state(record, 0)
            if state.get("original_question") == record.get("query"):
                problems.append(
                    f"cell {name!r} fell back to the query as original_question"
                )
        entry_headings = _state_headings(record)
        if branch.get("heading") == "absent" and any(entry_headings):
            problems.append(f"cell {name!r} unexpectedly carries an evidence heading")
        if branch.get("heading") == "mixed" and not (
            any(entry_headings) and not all(entry_headings)
        ):
            problems.append(
                f"cell {name!r} does not show both evidence heading cases: "
                f"{entry_headings}"
            )
        measured["heading_present"] += sum(1 for flag in entry_headings if flag)
        measured["heading_absent"] += sum(1 for flag in entry_headings if not flag)
        question_headings = _question_headings(record)
        measured["question_heading_present"] += sum(
            1 for flag in question_headings if flag
        )
        measured["question_heading_absent"] += sum(
            1 for flag in question_headings if not flag
        )

    # Two cells must not have produced the same state everywhere; otherwise the
    # matrix is one branch written nine times.
    if len(set(states.values())) < 2:
        problems.append("every cell produced the same state")
    if measured["heading_present"] < 1:
        problems.append("no state entry carries a heading")
    if measured["heading_absent"] < 1:
        problems.append("no state entry omits a heading")
    if measured["question_heading_present"] < 1:
        problems.append("no question carries candidate_heading")
    if measured["question_heading_absent"] < 1:
        problems.append("no question omits candidate_heading")
    if measured["previous_jev_score_states"] < 1:
        problems.append("no context state carries previous_jev_score")
    if not measured["merge_hops"]:
        problems.append("no cell exercised a duplicate-id merge")

    measured["states"] = len(states)
    if problems:
        raise BranchError("; ".join(problems))
    return measured


def _check_context_shapes(
    cell: dict, record: dict, states: list[dict], measured: dict
) -> list[str]:
    """Prove the context-only shapes a cell declares, from its own context.

    A state assertion alone cannot prove non-vacuity: a cell can lose the input
    shape it was written for while every state assertion still passes.  Each
    flag is therefore checked twice — the shape is present in the cell's
    context, and every state of the cell kept the documented behaviour for that
    shape.
    """
    problems: list[str] = []
    branch = cell.get("branch") or {}
    name = cell["name"]
    context = cell.get("context") or {}
    evidence = [
        entry for entry in context.get("evidence") or [] if isinstance(entry, dict)
    ]
    ids = [entry.get("id") for entry in evidence]
    last_by_id = {entry.get("id"): entry for entry in evidence}
    merged_per_state = [
        [
            entry
            for entry in state.get("previously_retrieved_evidence") or []
            if isinstance(entry, dict)
        ]
        for state in states
    ]

    if branch.get("context_evidence") == "empty":
        if evidence:
            problems.append(
                f"cell {name!r} declares an empty context evidence but carries "
                f"{len(evidence)} entries"
            )
        else:
            measured["empty_context_evidence"] = (
                measured.get("empty_context_evidence", 0) + 1
            )

    if branch.get("context_evidence") == "over-candidate-k":
        candidate_k = CONTEXT_CONFIG["candidate_k"]
        if len(evidence) <= candidate_k:
            problems.append(
                f"cell {name!r} carries {len(evidence)} context entrie(s); the "
                f"branch needs more than candidate_k {candidate_k}"
            )
        else:
            measured["context_over_candidate_k"] = (
                measured.get("context_over_candidate_k", 0) + 1
            )

    duplicates = sorted({entry_id for entry_id in ids if ids.count(entry_id) > 1})
    if branch.get("context_duplicate"):
        if not duplicates:
            problems.append(
                f"cell {name!r} declares a duplicate context id but carries none"
            )
        unique_ids = _unique(ids)
        for entries in merged_per_state:
            observed = [entry.get("passage_id") for entry in entries]
            if observed[: len(unique_ids)] != unique_ids:
                problems.append(
                    f"cell {name!r} merged {observed}, not the context's "
                    f"{unique_ids} (first position, last value)"
                )
                break
        for entry_id in duplicates:
            last = last_by_id[entry_id]
            for entries in merged_per_state:
                observed = [
                    entry for entry in entries if entry.get("passage_id") == entry_id
                ]
                if len(observed) != 1:
                    problems.append(
                        f"cell {name!r} merged {len(observed)} entries for the "
                        f"duplicate id {entry_id}"
                    )
                elif observed[0].get("title") != last.get("title"):
                    problems.append(
                        f"cell {name!r} kept {observed[0].get('title')!r} for the "
                        f"duplicate id {entry_id}, not the last value "
                        f"{last.get('title')!r}"
                    )
        measured["duplicate_ids"] = measured.get("duplicate_ids", 0) + len(duplicates)

    if branch.get("context_heading_empty"):
        empty = [
            entry_id
            for entry_id, entry in last_by_id.items()
            if entry.get("heading") == ""
        ]
        if not empty:
            problems.append(
                f"cell {name!r} declares a present-but-empty context heading but "
                "carries none"
            )
        for entry_id in empty:
            for entries in merged_per_state:
                observed = [
                    entry for entry in entries if entry.get("passage_id") == entry_id
                ]
                if observed and "heading" in observed[0]:
                    problems.append(
                        f"cell {name!r} rendered heading {observed[0]['heading']!r} "
                        f"for the empty-heading passage {entry_id}"
                    )
                    break
        measured["empty_heading_entries"] = (
            measured.get("empty_heading_entries", 0) + len(empty)
        )

    if branch.get("context_previous_score"):
        scored = [entry for entry in evidence if "previous_jev_score" in entry]
        if not scored:
            problems.append(
                f"cell {name!r} declares a context previous_jev_score but carries "
                "none"
            )
        for entries in merged_per_state:
            if any("previous_jev_score" in entry for entry in entries):
                problems.append(
                    f"cell {name!r} kept previous_jev_score through the merge"
                )
                break
        measured["context_previous_scores"] = (
            measured.get("context_previous_scores", 0) + len(scored)
        )

    if branch.get("decisions_verbatim"):
        expected = json.dumps(
            context.get("previous_decisions"),
            ensure_ascii=False,
            separators=(",", ":"),
        )
        for state in states:
            actual = json.dumps(
                state.get("previous_decisions"),
                ensure_ascii=False,
                separators=(",", ":"),
            )
            if actual != expected:
                problems.append(
                    f"cell {name!r} did not carry previous_decisions verbatim"
                )
                break
        measured["verbatim_decision_states"] = (
            measured.get("verbatim_decision_states", 0) + len(states)
        )

    if branch.get("merged_equals_round"):
        non_empty = False
        evidence_rounds = record.get("evidence") or []
        for hop, entries in enumerate(merged_per_state):
            round_ids = [
                entry["id"]
                for entry in (
                    evidence_rounds[hop] if hop < len(evidence_rounds) else []
                )
            ]
            non_empty = non_empty or bool(round_ids)
            observed = [entry.get("passage_id") for entry in entries]
            if observed != round_ids:
                problems.append(
                    f"cell {name!r} hop {hop} merged {observed}, not the round's "
                    f"evidence {round_ids}"
                )
        if not non_empty:
            problems.append(
                f"cell {name!r} declares merged==round but no hop carried round "
                "evidence"
            )
        measured["merged_equals_round"] = measured.get("merged_equals_round", 0) + 1

    return problems


def _check_merge(record: dict, state: dict, merge: dict, measured: dict) -> list[str]:
    """The §4 merge assertions: context position, current-round value."""
    problems: list[str] = []
    entries = state.get("previously_retrieved_evidence") or []
    by_id = {}
    for entry in entries:
        if isinstance(entry, dict) and "passage_id" in entry:
            by_id[entry["passage_id"]] = entry
    context_ids = [int(chunk_id) for chunk_id in merge["passage_ids"]]
    positions = [entry.get("passage_id") for entry in entries if isinstance(entry, dict)]
    expected = [chunk_id for chunk_id in context_ids if chunk_id in by_id]
    if not expected:
        problems.append("the merge cell lost every overlapping passage id")
    else:
        observed = [chunk_id for chunk_id in positions if chunk_id in set(context_ids)]
        if observed != [chunk_id for chunk_id in context_ids if chunk_id in set(observed)]:
            problems.append(
                f"the merge kept the current round's order {observed}, not the "
                f"context's {context_ids}"
            )
        measured["merge_hops"].append(merge["hop"])
    # The round's evidence records are the current values for the overlap.
    evidence = record.get("evidence") or []
    if merge["hop"] >= len(evidence):
        return problems + [
            f"the merge hop {merge['hop']} has no recorded evidence"
        ]
    round_titles = {
        record_entry["id"]: record_entry["title"]
        for record_entry in evidence[merge["hop"]]
    }
    for raw_id, context_title in (merge.get("context_titles") or {}).items():
        chunk_id = int(raw_id)
        entry = by_id.get(chunk_id)
        if entry is None:
            continue
        if entry.get("title") == context_title:
            problems.append(
                f"passage {chunk_id} kept the context's title instead of the "
                "current round's"
            )
        elif chunk_id in round_titles and entry.get("title") != round_titles[chunk_id]:
            problems.append(
                f"passage {chunk_id} carries {entry.get('title')!r}, not the "
                f"current round's {round_titles[chunk_id]!r}"
            )
        if entry.get("previous_jev_score") is not None:
            problems.append(
                f"passage {chunk_id} kept previous_jev_score through the merge"
            )
    return problems


# --------------------------------------------------------------------------
# The documented `--context` file


def serialise(context: dict) -> str:
    """One context's write format: the exact bytes `write` produces."""
    return json.dumps(context, ensure_ascii=False, separators=(",", ":"))


def write(path: Path, context: dict) -> None:
    """Write one context file, compact and UTF-8 (`ensure_ascii=False`)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(serialise(context), encoding="utf-8")


def cell_files(work: Path, cells: list[dict]) -> dict[str, Path]:
    """Write each cell's context file and return `name -> path`."""
    files: dict[str, Path] = {}
    for cell in cells:
        if cell["context"] is None:
            continue
        path = work / f"context-{cell['name']}.json"
        write(path, cell["context"])
        files[cell["name"]] = path
    return files
