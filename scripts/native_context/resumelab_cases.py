"""Synthetic histories and independently specified retrieval and answer expectations."""

from dataclasses import dataclass
import re

import witness_semantic


SHARED = "SCOPE-COLLISION-4107"
FOREIGN = f"{SHARED} belongs to cobalt quarantine. QUARANTINE-FOREIGN-6145."
PREFIX = "Routine gateway diagnostic: acknowledged heartbeat. " * 11
SOURCES = {
    "lease": witness_semantic.SOURCES[0],
    "latency": "DNS lookup time caused slow startup. Lowered resolver latency using an in-process cache.",
    "handshake": "The TLS handshake succeeded. Packet capture ruled out dropped SYN packets.",
    "quota": "Worker startup failed when the cgroup exhausted its process quota.",
    "old": "The earlier retain decision for src/old.rs was cancelled during migration.",
    "current": "Use defer for the renamed implementation at src/new.rs. This supersedes retain.",
    "error": "The compiler stopped with E0425 at src/new.rs:34 because the symbol was undefined.",
    "prefix_bad": PREFIX + "The checksum passed. The payload was eligible for release.",
    "prefix_good": PREFIX + "Corrupted payload detected. The envelope went to quarantine.",
    "local": f"{SHARED} belongs to the public amber sandbox. AMBER-LOCAL-9234.",
}


@dataclass(frozen=True)
class Case:
    name: str
    query: str
    evidence: tuple[tuple[str, str], ...] = ()

    @property
    def relevant(self):
        return {source for source, _ in self.evidence}


CASES = (
    Case("english_paraphrase", "Which safeguard blocks split brain when an assignment lapses?",
         (("lease", "A fencing token"),)),
    Case("russian_to_english", witness_semantic.QUESTION, (("lease", "A fencing token"),)),
    Case("plausible_causes", "What stopped the workers from launching?",
         (("quota", "exhausted its process quota"),)),
    Case("reversed_decision", "What policy replaced retain during migration?",
         (("current", "Use defer"),)),
    Case("exact_error", "E0425", (("error", "E0425"),)),
    Case("case_sensitive", "e0425", (("error", "E0425"),)),
    Case("renamed_path", "src/new.rs", (("current", "src/new.rs"), ("error", "src/new.rs"))),
    Case("long_shared_prefix", "Which invalid message was isolated from publication?",
         (("prefix_good", "The envelope went to quarantine"),)),
    Case("absent_fact", "What is the authorization code for the lunar permit?"),
    Case("two_sessions", SHARED, (("local", "AMBER-LOCAL-9234"),)),
)
K_VALUES = (1, 3, 5)


def words(text):
    return set(re.findall(r"\w+", text.casefold()))


def source_of(hit):
    excerpt, offset = hit.get("excerpt"), hit.get("offset")
    if not isinstance(excerpt, str) or not excerpt or type(offset) is not int or offset < 0:
        return None
    excerpt = excerpt.encode()
    candidates = [
        source for source, raw in SOURCES.items()
        if raw.encode()[offset:offset + len(excerpt)] == excerpt
    ]
    return candidates[0] if len(candidates) == 1 else None


def evidence_hit(case, hits):
    for hit in hits:
        for source, fact in case.evidence:
            if source_of(hit) == source and fact in hit["excerpt"]:
                return hit
    return None


def assess(case, page, restored=None):
    hits = page.get("matches")
    observed = isinstance(hits, list)
    hits = hits if observed else []
    labels = [source_of(hit) for hit in hits]
    rank = next((i for i, label in enumerate(labels, 1) if label in case.relevant), None)
    hit = evidence_hit(case, hits)
    verified = bool(hit and restored and restored.get("source") == hit["source"]
                    and restored.get("offset") == hit["offset"]
                    and restored.get("text") == hit["excerpt"])
    missing = sorted(case.relevant - set(labels)) if observed else None
    denominator = len(case.relevant)
    status = "unmeasured"
    if observed and denominator:
        if not missing:
            status = "complete"
        elif rank is None:
            status = "failed"
        else:
            status = "partial"
    return {
        "retrieval_status": status,
        "rank": rank,
        "mrr": (1 / rank if rank else 0) if observed and denominator else None,
        "recall": {str(k): len(set(labels[:k]) & case.relevant) / denominator for k in K_VALUES}
        if observed and denominator else None,
        "labels": labels,
        "missing_sources": missing if denominator else None,
        "distractor_count": sum(label not in case.relevant for label in labels) if observed else None,
        "verbatim_restore": verified if hit else None,
        "superseded_before_current": case.name == "reversed_decision" and "old" in labels
        and (rank is None or labels.index("old") < rank - 1),
    }
