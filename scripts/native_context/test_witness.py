"""Contracts of the isolated synthetic CLI witnesses."""
import re
import tomllib
import unittest

import witness_grep
import witness_semantic
from runner import settings


class WitnessFixtures(unittest.TestCase):
    def test_grep_fixture_is_fixed_across_goals(self):
        lines = witness_grep.fixture_lines()
        self.assertEqual(len(lines), 100)
        self.assertEqual([i for i, line in enumerate(lines, 1) if 'lost ownership' in line], [97])
        for goal in (1, 50, 97, 100):
            self.assertIn(f'marker_{goal:03d}', lines[goal - 1])
            self.assertIn(f'marker_{goal:03d}', witness_grep.target_for(goal))
        self.assertNotIn('marker_101', '\n'.join(lines))
        self.assertNotEqual(witness_grep.target_for(1), witness_grep.target_for(97))

    def test_arms_keep_same_digest_flags(self):
        for rank in ('off', 'lexical', 'neural', 'hybrid'):
            config = tomllib.loads(settings({'native_ranking': rank}, 'digest'))['compaction']
            self.assertEqual(config, {'native_context': 'digest', 'native_ranking': rank})

    def test_translation_fixture_has_no_shared_words(self):
        terms = lambda s: set(re.findall(r'[^\W\d_]+', s.casefold()))
        self.assertFalse(terms(witness_semantic.QUESTION) & terms(witness_semantic.SOURCES[0]))
        self.assertIn('src/new.rs', witness_semantic.SOURCES[2])
        self.assertIn('reversed', witness_semantic.SOURCES[2])
        self.assertEqual(len(witness_semantic.SOURCES), 4)


if __name__ == '__main__':
    unittest.main()
