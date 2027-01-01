import unittest

from p1_proof import validate


SOURCE = "a" * 64
FACT = "b" * 64
PREFIX = "c" * 64
FIXTURE = dict(source_sha256=SOURCE, fact_sha256=FACT)


def positive_proof(attempt_id="attempt-1"):
    """Return a fresh synthetic receipt with a complete selected-block trace."""
    candidate = dict(candidate_id="candidate-1", source_sha256=SOURCE)
    folded = dict(block_id="block-1", receipt_id="fold-1")
    events = [
        dict(kind="eligibility", surface="stages", closed_groups=9, protected_groups=2),
        dict(kind="offer", **candidate),
        dict(kind="evidence", **candidate),
        dict(kind="fold_request", **candidate),
        dict(kind="deferred", **candidate, **folded),
        dict(kind="warm", **folded, prefix_sha256=PREFIX, expected_prefix_sha256=PREFIX,
             original_present=True),
        dict(kind="projection", **folded, capture="outbound", request_id="request-2",
             source_sha256=SOURCE, canonical_sha256=SOURCE, logical_match=True, serialized_match=True,
             original_logical_count=0, original_serialized_count=0, fact_visible_before_restore=False,
             logical_bytes=300, serialized_bytes=650, control_logical_bytes=900,
             control_serialized_bytes=1450),
        dict(kind="restart", generation=1),
        dict(kind="restore", block_id="block-1", source_sha256=SOURCE, restored_sha256=SOURCE,
             operation="context_restore", authorized=True),
        dict(kind="recovered", fact_sha256=FACT, original_in_prefix=False),
        dict(kind="restart", generation=2),
    ]
    session_hash = "d" * 64
    events = [dict(event, seq=i, attempt_id=attempt_id, session_hash=session_hash)
              for i, event in enumerate(events)]
    return dict(events=events, attempt_id=attempt_id, session_hash=session_hash)


class ProofTest(unittest.TestCase):
    def test_actual_projection_and_exact_authorized_restore(self):
        proof = validate(positive_proof(), FIXTURE, True)
        self.assertTrue(all(proof["flags"].values()))
        self.assertEqual(proof["reasons"], [])

    def test_correct_answer_without_fold_retains_task_success(self):
        proof = validate(None, FIXTURE, True)
        self.assertTrue(proof["flags"]["task_accepted"])
        for key, value in proof["flags"].items():
            if key != "task_accepted":
                self.assertFalse(value, key)
        self.assertEqual(proof["reasons"], ["missing_p1_events"])

    def test_corrupted_grade_evidence(self):
        changes = (
            (6, {"session_hash": "f" * 64}, "unlinked_attempt_or_session"),
            (6, {"attempt_id": "another-attempt"}, "unlinked_attempt_or_session"),
            (6, {"request_id": ""}, "missing_or_wrong_outbound_projection"),
            (6, {"capture": "hypothetical"}, "missing_or_wrong_outbound_projection"),
            (2, {"candidate_id": "another-candidate"}, "wrong_candidate_evidence"),
            (6, {"receipt_id": "another-receipt"}, "missing_or_wrong_outbound_projection"),
            (6, {"block_id": "another-block"}, "missing_or_wrong_outbound_projection"),
            (6, {"original_serialized_count": 1}, "missing_or_wrong_outbound_projection"),
            (6, {"canonical_sha256": "f" * 64}, "missing_or_wrong_outbound_projection"),
            (6, {"fact_visible_before_restore": True}, "answer_visible_before_restore"),
            (8, {"operation": "read_result"}, "unauthorized_or_wrong_restore_source"),
            (8, {"authorized": False}, "unauthorized_or_wrong_restore_source"),
            (8, {"source_sha256": "f" * 64}, "unauthorized_or_wrong_restore_source"),
            (8, {"restored_sha256": "f" * 64}, "restore_not_exact"),
            (9, {"original_in_prefix": True}, "restore_not_exact"),
            (5, {"prefix_sha256": "f" * 64}, "warm_prefix_changed"),
            (7, {"generation": 2}, "missing_restart_proof"),
            (0, {"surface": "provider_native"}, "ineligible_history_or_route"),
        )
        for i, update, reason in changes:
            with self.subTest(i=i, update=update):
                proof = positive_proof()
                proof["events"][i].update(update)
                result = validate(proof, FIXTURE, True)
                self.assertTrue(result["flags"]["task_accepted"])
                self.assertFalse(result["flags"]["p1_proven"])
                self.assertIn(reason, result["reasons"])

    def test_truncated_and_out_of_order_evidence(self):
        proof = positive_proof()
        proof["events"].pop()
        result = validate(proof, FIXTURE, True)
        self.assertTrue(result["flags"]["projection_sent"])
        self.assertFalse(result["flags"]["p1_proven"])
        self.assertEqual(result["reasons"], ["missing_restart_proof"])
        proof = positive_proof()
        events = proof["events"]
        events[5], events[6] = events[6], events[5]
        self.assertEqual(validate(proof, FIXTURE, True)["reasons"], ["events_out_of_order"])
        for index, event in enumerate(events):
            event["seq"] = index
        self.assertEqual(validate(proof, FIXTURE, True)["reasons"], ["invalid_event_sequence"])


if __name__ == "__main__":
    unittest.main()
