"""Check outcome scoring against independently specified fixture bytes."""

import unittest

from resumelab import S_ARMS, summarize
from resumelab_cases import CASES, PREFIX, SOURCES, assess, source_of, words


def case(name):
    return next(item for item in CASES if item.name == name)


def passage(source, text=None, offset=0):
    return dict(source=f"result-{source}", offset=offset,
                excerpt=SOURCES[source] if text is None else text)


def restore(hit):
    return {"source": hit["source"], "offset": hit["offset"], "text": hit["excerpt"]}


class ResumeLabTest(unittest.TestCase):
    def test_search_matrix_has_each_s_variant(self):
        self.assertEqual(len(set(S_ARMS)), 13)
        self.assertIn("B-S", S_ARMS)
        self.assertIn("D-H-S-K", S_ARMS)

    def test_zero_overlap_has_observable_ground_truth(self):
        question = case("english_paraphrase")
        self.assertFalse(words(question.query) & words(SOURCES["lease"]))
        match = passage("lease")
        page = {"matches": [passage("latency"), match]}
        result = assess(question, page, restore(match))
        self.assertEqual(result["recall"], {"1": 0.0, "3": 1.0, "5": 1.0})
        self.assertEqual(result["mrr"], 0.5)
        self.assertEqual(result["retrieval_status"], "complete")
        self.assertTrue(result["verbatim_restore"])

    def test_recall_counts_distinct_sources_and_keeps_irrelevant_ranks(self):
        error, current = passage("error"), passage("current")
        result = assess(case("renamed_path"), {"matches": [passage("old"), error, error, current]})
        self.assertEqual(result["recall"], {"1": 0.0, "3": 0.5, "5": 1.0})
        self.assertEqual(result["mrr"], 0.5)

    def test_absent_fact_counts_distractors_without_grading_model_behavior(self):
        result = assess(case("absent_fact"), {"matches": [passage("lease")]})
        self.assertEqual(result["distractor_count"], 1)
        self.assertEqual(result["retrieval_status"], "unmeasured")
        self.assertIsNone(result["recall"])
        summary = summarize({"cases": {"absent_fact": result}})
        self.assertEqual(summary["absent_fact_distractors"], 1)
        self.assertFalse(summary["model_behavior_measured"])
        self.assertEqual(summary["restored_citations"], 0)

    def test_all_relevant_sources_can_be_missed_with_a_valid_response(self):
        result = assess(case("renamed_path"), {"matches": [passage("old")]})
        self.assertEqual(result["retrieval_status"], "failed")
        self.assertEqual(result["missing_sources"], ["current", "error"])
        self.assertEqual(result["recall"], {"1": 0.0, "3": 0.0, "5": 0.0})
        self.assertIsNone(result["verbatim_restore"])

    def test_missing_transport_has_no_retrieval_score(self):
        result = assess(case("renamed_path"), {"tool_error": "missing response"})
        self.assertEqual(result["retrieval_status"], "unmeasured")
        self.assertIsNone(result["recall"])
        self.assertIsNone(result["distractor_count"])

    def test_partial_retrieval_lists_missing_sources(self):
        result = assess(case("renamed_path"), {"matches": [passage("error")]})
        self.assertEqual(result["retrieval_status"], "partial")
        self.assertEqual(result["missing_sources"], ["current"])
        self.assertEqual(result["recall"]["5"], 0.5)

    def test_restored_text_must_match_the_source_and_byte_offset(self):
        hit = passage("lease")
        page = {"matches": [hit]}
        for change in ({"source": "other"}, {"offset": 1}, {"text": "A fencing token"}):
            with self.subTest(change=change):
                result = assess(case("english_paraphrase"), page, restore(hit) | change)
                self.assertEqual(result["rank"], 1)
                self.assertFalse(result["verbatim_restore"])
                self.assertEqual(result["retrieval_status"], "complete")

    def test_old_policy_never_gets_credit_for_current_decision(self):
        old, current = passage("old"), passage("current")
        result = assess(case("reversed_decision"), {"matches": [old, current]}, restore(old))
        self.assertEqual(result["rank"], 2)
        self.assertTrue(result["superseded_before_current"])
        self.assertFalse(result["verbatim_restore"])

    def test_shared_prefix_cannot_identify_a_source(self):
        self.assertIsNone(source_of(passage("prefix_good", PREFIX)))
        suffix = "Corrupted payload detected."
        self.assertEqual(source_of(passage("prefix_good", suffix, len(PREFIX.encode()))), "prefix_good")


if __name__ == "__main__":
    unittest.main()
