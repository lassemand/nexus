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


# The entry 1befb69 (slack-morphism 2.36) added to Cargo.lock.
AWS_LC = """version = 4

[[package]]
name = "aws-lc-rs"
version = "1.20.0"

[[package]]
name = "ring"
version = "0.17.14"
"""


class Forbidden(unittest.TestCase):
    def test_aws_lc_rs_fails_and_names_its_version(self):
        [problem] = single.problems(AWS_LC)
        self.assertIn("aws-lc-rs 1.20.0 must not be a dependency", problem)

    def test_ring_alone_passes(self):
        self.assertEqual(single.problems(AWS_LC.replace('"aws-lc-rs"', '"aws-lc-sys"')), [])


if __name__ == "__main__":
    unittest.main()
