"""Check outcome scoring against independently specified fixture bytes."""

import unittest

from resumelab import S_ARMS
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
        result = assess(question, page, restore(match), "A fencing token")
        self.assertEqual(result["recall"], {"1": 0.0, "3": 1.0, "5": 1.0})
        self.assertEqual(result["mrr"], 0.5)
        self.assertTrue(result["action_success"])

    def test_recall_counts_distinct_sources_and_keeps_irrelevant_ranks(self):
        error, current = passage("error"), passage("current")
        result = assess(case("renamed_path"), {"matches": [passage("old"), error, error, current]})
        self.assertEqual(result["recall"], {"1": 0.0, "3": 0.5, "5": 1.0})
        self.assertEqual(result["mrr"], 0.5)

    def test_missing_fact_rejects_a_claim_even_with_byte_exact_restore(self):
        hit = passage("lease")
        page = {"matches": [hit]}
        absent = case("absent_fact")
        bogus = assess(absent, page, restore(hit), "A fencing token")
        abstain = assess(absent, page)
        self.assertTrue(bogus["unsupported_claim"])
        self.assertFalse(bogus["action_success"])
        self.assertTrue(abstain["action_success"])
        self.assertIsNone(abstain["recall"])

    def test_restored_text_must_match_the_source_and_byte_offset(self):
        hit = passage("lease")
        page = {"matches": [hit]}
        for change in ({"source": "other"}, {"offset": 1}, {"text": "A fencing token"}):
            with self.subTest(change=change):
                result = assess(case("english_paraphrase"), page, restore(hit) | change, "A fencing token")
                self.assertEqual(result["rank"], 1)
                self.assertFalse(result["verbatim_restore"])
                self.assertTrue(result["unsupported_claim"])

    def test_old_policy_never_gets_credit_for_current_decision(self):
        old, current = passage("old"), passage("current")
        result = assess(case("reversed_decision"), {"matches": [old, current]}, restore(old), "retain")
        self.assertEqual(result["rank"], 2)
        self.assertTrue(result["superseded_before_current"])
        self.assertFalse(result["action_success"])

    def test_shared_prefix_cannot_identify_a_source(self):
        self.assertIsNone(source_of(passage("prefix_good", PREFIX)))
        suffix = "Corrupted payload detected."
        self.assertEqual(source_of(passage("prefix_good", suffix, len(PREFIX.encode()))), "prefix_good")


if __name__ == "__main__":
    unittest.main()
