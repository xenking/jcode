"""The recipe for each published arm must match its replay configuration."""

import re
import tomllib
import unittest
from pathlib import Path

from matrix import ARMS


class ConfigurationGuide(unittest.TestCase):
    def test_all_recipes_match_planned_arms(self):
        source = Path(__file__).resolve().parents[2] / "docs/NATIVE_CONTEXT_RELEVANCE.md"
        examples = re.findall(r"^### ([A-Z0-9-]+)\n(?:(?!^### ).)*?^```toml\n(.*?)^```$",
                              source.read_text(), re.M | re.S)
        self.assertEqual([name for name, _ in examples],
                         ["A0", "C", "D", "C-L", "C-Q", "C-H", "B-S", "D-K", "D-H-S-K"])
        defaults = dict(native_context="off", native_ranking="off",
                        native_semantic_search=False, native_cold_resume=False)
        for name, snippet in examples:
            with self.subTest(arm=name):
                values = tomllib.loads(snippet)
                self.assertEqual(set(values), {"compaction"})
                planned = tomllib.loads(ARMS[name].config({})).get("compaction", {})
                self.assertEqual(defaults | values["compaction"], defaults | planned)
