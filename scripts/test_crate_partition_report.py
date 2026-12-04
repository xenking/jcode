#!/usr/bin/env python3
"""Contracts for the crate partition estimator, without a Cargo build."""

from pathlib import Path
import unittest

from crate_partition_report import (
    ROOT, Package, estimate, feedback_edges, module_cycles, module_edges, module_owners, references,
)


def package(name, sources, modules, aliases=None, globs=()):
    files = {Path(path): text for path, text in sources.items()}
    refs = {p: list(references(text, p.name == "lib.rs")) for p, text in files.items()}
    return Package(ROOT / name, aliases or {}, files, set(modules),
                   module_owners(files, set(modules)), refs, set(globs))


class PartitionReportTests(unittest.TestCase):
    def test_grouped_imports_and_inline_paths_ignore_comments_and_literals(self):
        source = '''pub use jcode_base::*;
use {crate::{session::{self, Id}, storage}, jcode_app_core::server as daemon};
/* outer /* crate::discard */ jcode_base::discard */
const SAMPLE: &str = r#"use crate::discard; //"#;
fn f() { let _ = crate::logging::init(); }
'''
        self.assertEqual(list(references(source, is_lib=True)), [
            ("jcode_base", "*", 1, True),
            ("crate", "session", 2, False),
            ("crate", "session", 2, False),
            ("crate", "storage", 2, False),
            ("jcode_app_core", "server", 2, False),
            ("crate", "logging", 5, False),
        ])

    def test_path_attribute_keeps_sibling_file_with_its_owner(self):
        files = {
            Path("src/server.rs"): '#[path = "recovery.rs"]\nmod recovery;',
            Path("src/recovery.rs"): "",
            Path("src/server/transport.rs"): "",
            Path("src/lib.rs"): "pub mod server;",
        }
        self.assertEqual(module_owners(files, {"server"}), {
            path: "server" for path in files if path.name != "lib.rs"
        })

    def test_reexport_can_cause_a_cycle_and_direct_routing_can_break_it(self):
        packages = {
            "jcode-base": package("base", {
                "src/lib.rs": "pub mod leaf;\npub mod store;\n",
                "src/leaf.rs": "pub use crate::store::State;\n",
                "src/store.rs": "pub struct State;\n",
            }, {"leaf", "store"}),
            "app": package("app", {"src/lib.rs": "pub use jcode_base::*;\n"}, set(),
                           {"jcode_base": "jcode-base"}, {"jcode-base"}),
            "cli": package("cli", {"src/lib.rs": "use app::leaf::State;\n"}, set(), {"app": "app"}),
        }
        split = {"jcode-base": {"leaf": "leaf"}}
        direct = estimate(packages, split, (), False)
        self.assertTrue(direct["acyclic"])
        self.assertEqual(direct["pieces"]["leaf"]["rebuild_pct"], 33.3)
        facade = estimate(packages, split, (), True)
        self.assertFalse(facade["acyclic"])
        self.assertIn("jcode-base:leaf", facade["cycles"][0])
        self.assertIn("leaf:jcode-base", facade["cycles"][0])
        cut = estimate(packages, split, ["jcode-base:leaf"], True)
        self.assertTrue(cut["acyclic"])
        self.assertIn("jcode-base:leaf", cut["hypothetical_cuts"])

    def test_module_cycles_report_largest_first_and_exclude_noncyclic_edges(self):
        pkg = package("demo", {
            "src/a.rs": "use crate::b;",
            "src/b.rs": "use demo::a;",
            "src/c.rs": '#[path = "extra.rs"]\nmod extra;\nuse crate::{a, d};',
            "src/extra.rs": "use crate::d;",
            "src/d/child.rs": "fn run() { crate::e::run(); }",
            "src/e.rs": "use crate::c;",
            "src/lib.rs": "pub use crate::c::*;",
            "tests/example.rs": "use crate::e;",
        }, {"a", "b", "c", "d", "e"})
        self.assertEqual(module_cycles("demo", pkg), [
            {"modules": ["c", "d", "e"], "edges": {
                "c:d": ["demo/src/c.rs:3", "demo/src/extra.rs:1"],
                "d:e": ["demo/src/d/child.rs:1"],
                "e:c": ["demo/src/e.rs:1"],
            }},
            {"modules": ["a", "b"], "edges": {
                "a:b": ["demo/src/a.rs:1"],
                "b:a": ["demo/src/b.rs:1"],
            }},
        ])

    def test_exact_feedback_set_prefers_one_expensive_cut_to_two_cheap_cuts(self):
        edges = {"a:b": list(range(9)), "b:c": [1], "c:a": [1], "b:d": [1], "d:a": [1]}
        plan = feedback_edges(list("abcd"), edges)
        self.assertEqual(plan, {
            "method": "exact", "lower_bound": 1, "edge_count": 1, "site_count": 9, "cuts": {"a:b": 9},
        })

    def test_production_ignores_test_items_and_test_module_descendants(self):
        pkg = package("demo", {
            "src/lib.rs": "mod a;\nmod b;\nmod c;\n",
            "src/a.rs": '''#[cfg(test)]
#[path = "cross_layer.rs"]
mod cross_layer;
#[cfg(any(test, feature = "test-support"))]
mod test_support;
#[test]
fn probe() { crate::b::probe(); }
#[cfg(not(test))]
fn run() { crate::c::run(); }
#[cfg(any(test, feature = "production-optional"))]
mod optional { use crate::c; }
''',
            "src/cross_layer.rs": 'include!("cross_layer_probe.rs");\nuse crate::b;',
            "src/cross_layer_probe.rs": "use crate::b;",
            "src/a/test_support.rs": "use crate::b;",
            "src/b.rs": "use crate::a;",
            "src/c.rs": "",
        }, {"a", "b", "c"})
        self.assertIn(("a", "b"), module_edges("demo", pkg))
        self.assertEqual(module_edges("demo", pkg, production=True), {
            ("a", "c"): {"demo/src/a.rs:9", "demo/src/a.rs:11"},
            ("b", "a"): {"demo/src/b.rs:1"},
        })

    def test_exact_feedback_set_breaks_cardinality_ties_by_site_count(self):
        plan = feedback_edges(list("abc"), {"a:b": [1, 2], "b:c": [1, 2, 3], "c:a": [1]})
        self.assertEqual(plan["cuts"], {"c:a": 1})

    def test_greedy_plan_packs_disjoint_cycles_and_leaves_a_dag(self):
        modules = [f"m{i}" for i in range(17)]
        edges = {f"{source}:{target}": [1] for source, target in zip(modules, modules[1:] + modules[:1])}
        edges.update({"m1:m0": [2], "m3:m2": [2]})
        plan = feedback_edges(modules, edges)
        self.assertEqual(plan["method"], "greedy")
        self.assertEqual(plan["lower_bound"], 2)
        self.assertEqual(plan["edge_count"], 2)
        sources = {f"src/{module}.rs": "\n".join(f"use crate::{edge.split(':')[1]};"
                                                  for edge in edges.keys() - plan["cuts"].keys()
                                                  if edge.startswith(f"{module}:"))
                   for module in modules}
        self.assertEqual(module_cycles("demo", package("demo", sources, modules)), [])


if __name__ == "__main__":
    unittest.main()
