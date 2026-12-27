#!/usr/bin/env python3
"""Tests for check-rustls-providers.py's parsing, without cargo."""

import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "providers", Path(__file__).with_name("check-rustls-providers.py")
)
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


class ParseTree(unittest.TestCase):
    def test_one_line_with_features(self):
        self.assertEqual(
            check.parse_tree("rustls v0.23.49|ring,std,tls12\n"),
            [("0.23.49", {"ring", "std", "tls12"})],
        )

    def test_dev_dependency_header_and_repeats(self):
        out = "rustls v0.23.49|ring,std\n[dev-dependencies]\nrustls v0.23.49|ring,std\n"
        self.assertEqual(len(check.parse_tree(out)), 2)

    def test_a_marked_line_still_parses(self):
        self.assertEqual(
            check.parse_tree("rustls v0.23.49 (*)|aws_lc_rs,ring\n"),
            [("0.23.49", {"aws_lc_rs", "ring"})],
        )

    def test_no_features(self):
        self.assertEqual(check.parse_tree("rustls v0.23.49|\n"), [("0.23.49", set())])

    def test_other_lines_are_ignored(self):
        self.assertEqual(check.parse_tree("warning: something\nrustix v1.0.0|std\n"), [])


class Providers(unittest.TestCase):
    def test_ring_only(self):
        self.assertEqual(check.providers({"ring", "std", "tls12"}), {"ring"})

    def test_both_is_two(self):
        self.assertEqual(check.providers({"ring", "aws_lc_rs"}), {"ring", "aws-lc-rs"})

    def test_aliases_count_once(self):
        self.assertEqual(check.providers({"aws_lc_rs", "aws-lc-rs", "fips"}), {"aws-lc-rs"})

    def test_none(self):
        self.assertEqual(check.providers({"std", "logging"}), set())


if __name__ == "__main__":
    unittest.main()
