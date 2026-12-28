#!/usr/bin/env python3
"""Tests of check-single-version.py."""

import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("single", Path(__file__).with_name("check-single-version.py"))
single = importlib.util.module_from_spec(spec)
spec.loader.exec_module(single)

# The two entries PR #465's Cargo.lock had.
SPLIT = """version = 4

[[package]]
name = "metrics"
version = "0.24.6"

[[package]]
name = "metrics"
version = "0.25.1"
"""


class SingleVersion(unittest.TestCase):
    def test_a_split_fails_and_names_both_versions(self):
        [problem] = single.problems(SPLIT)
        self.assertIn("2 versions of metrics: 0.24.6, 0.25.1", problem)

    def test_one_version_and_other_duplicates_pass(self):
        lock = SPLIT.replace('"metrics"', '"metrics-util"', 1)
        self.assertEqual(single.problems(lock), [])
        self.assertEqual(single.problems(SPLIT.replace('"metrics"', '"rand"')), [])


if __name__ == "__main__":
    unittest.main()
