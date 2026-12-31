"""Validate one P1 transition from redacted observations of the actual send path."""

import re


DIGEST = re.compile(r"[a-f0-9]{64}")
STEPS = ("eligibility", "offer", "evidence", "fold_request", "deferred", "warm",
         "projection", "restart", "restore", "recovered", "restart")


def digest(value):
    return isinstance(value, str) and DIGEST.fullmatch(value) is not None


def identifier(value):
    return isinstance(value, str) and bool(value.strip())


def count(value, minimum=0):
    return type(value) is int and value >= minimum


def validate(proof, fixture, task_accepted, *, expected_attempt_id=None):
    """Check one ordered transition. A producer must observe and redact events independently.

    Supply only the listed event kinds for a selected attempt, in capture order.
    'projection' describes the actual serialized transport and its logical context.
    A hypothetical projection can supply control measurements, never the outbound event.
    Each event shares the isolated attempt ID and pseudonymous session hash.
    Fixture hashes identify the expected source and recovered fact before execution.
    """
    flags = dict(task_accepted=task_accepted, p1_eligible=False, offer_observed=False,
                 fold_requested=False, fold_accepted=False, projection_sent=False,
                 restored_exactly=False, source_authorized=False, p1_proven=False)
    reasons, measurements = [], {}

    def result():
        return dict(flags=flags, reasons=reasons, measurements=measurements)

    events = proof.get("events") if isinstance(proof, dict) else None
    if not events:
        reasons.append("missing_p1_events")
        return result()
    if (not isinstance(events, list) or any(not isinstance(event, dict) for event in events) or
            any(not count(event.get("seq")) for event in events)):
        reasons.append("malformed_event_stream")
        return result()
    session_hash = proof.get("session_hash")
    attempt_id = proof.get("attempt_id")
    if (not digest(session_hash) or not identifier(attempt_id) or
            (expected_attempt_id is not None and attempt_id != expected_attempt_id) or
            any(event.get("session_hash") != session_hash or event.get("attempt_id") != attempt_id
                for event in events)):
        reasons.append("unlinked_attempt_or_session")
        return result()
    positions = [event["seq"] for event in events]
    if any(left >= right for left, right in zip(positions, positions[1:])):
        reasons.append("events_out_of_order")
        return result()
    kinds = tuple(event.get("kind") for event in events)
    if kinds != STEPS[:len(kinds)]:
        reasons.append("invalid_event_sequence")
        return result()

    src = fixture["source_sha256"]
    fact = fixture["fact_sha256"]
    eligibility, offer, evidence, request, deferred, warm, projection, restart, restore, recovered, again = (
        events + [{}] * (len(STEPS) - len(events))
    )
    candidate = offer.get("candidate_id")
    block = deferred.get("block_id")
    receipt = deferred.get("receipt_id")
    flags["p1_eligible"] = (eligibility.get("surface") == "stages" and
                            count(eligibility.get("closed_groups"), 3) and
                            type(eligibility.get("protected_groups")) is int and
                            eligibility["protected_groups"] == 2)
    flags["offer_observed"] = identifier(candidate) and offer.get("source_sha256") == src

    def candidate_matches(event):
        return (identifier(candidate) and event.get("candidate_id") == candidate and
                event.get("source_sha256") == src)

    def block_matches(event):
        return identifier(block) and event.get("block_id") == block

    def receipt_matches(event):
        return block_matches(event) and identifier(receipt) and event.get("receipt_id") == receipt

    flags["fold_requested"] = candidate_matches(request)
    flags["fold_accepted"] = candidate_matches(deferred) and identifier(block) and identifier(receipt)
    warm_prefix = warm.get("prefix_sha256")
    warm_unchanged = (receipt_matches(warm) and digest(warm_prefix) and
                      warm_prefix == warm.get("expected_prefix_sha256") and
                      warm.get("original_present") is True)
    flags["projection_sent"] = (
        receipt_matches(projection) and projection.get("capture") == "outbound" and
        identifier(projection.get("request_id")) and projection.get("source_sha256") == src and
        projection.get("canonical_sha256") == src and projection.get("logical_match") is True and
        projection.get("serialized_match") is True and
        all(type(projection.get(key)) is int and projection[key] == 0
            for key in ("original_logical_count", "original_serialized_count")) and
        all(count(projection.get(key), 1) for key in
            ("logical_bytes", "serialized_bytes", "control_logical_bytes", "control_serialized_bytes"))
    )
    if flags["projection_sent"]:
        for kind in ("logical", "serialized"):
            actual, control = projection[f"{kind}_bytes"], projection[f"control_{kind}_bytes"]
            measurements[kind] = dict(actual_bytes=actual, control_bytes=control, delta_bytes=actual - control)
    flags["source_authorized"] = (block_matches(restore) and restore.get("source_sha256") == src and
                                  restore.get("operation") == "context_restore" and
                                  restore.get("authorized") is True)
    flags["restored_exactly"] = (block_matches(restore) and restore.get("restored_sha256") == src and
                                 recovered.get("fact_sha256") == fact and
                                 recovered.get("original_in_prefix") is False)
    restart_generation, final_generation = restart.get("generation"), again.get("generation")
    checks = {
        "ineligible_history_or_route": flags["p1_eligible"],
        "missing_or_wrong_offer": flags["offer_observed"],
        "wrong_candidate_evidence": candidate_matches(evidence),
        "missing_or_wrong_fold_request": flags["fold_requested"],
        "missing_or_wrong_deferred_receipt": flags["fold_accepted"],
        "warm_prefix_changed": warm_unchanged,
        "missing_or_wrong_outbound_projection": flags["projection_sent"],
        "answer_visible_before_restore": projection.get("fact_visible_before_restore") is False,
        "unauthorized_or_wrong_restore_source": flags["source_authorized"],
        "restore_not_exact": flags["restored_exactly"],
        "missing_restart_proof": (count(restart_generation, 1) and
                                  count(final_generation, restart_generation + 1)),
    }
    reasons.extend(reason for reason, ok in checks.items() if not ok)
    flags["p1_proven"] = not reasons
    return result()
