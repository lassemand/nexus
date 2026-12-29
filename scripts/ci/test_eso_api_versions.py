#!/usr/bin/env python3
"""Tests of check-eso-api-versions.py, without helm or the network."""

import importlib.util
import pathlib
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "check", pathlib.Path(__file__).with_name("check-eso-api-versions.py")
)
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


def crd(*versions):
    entries = "".join(
        f"    - additionalPrinterColumns:\n        - name: AGE\n      name: {name}\n"
        f"      served: {str(served).lower()}\n      storage: {str(served).lower()}\n"
        for name, served in versions
    )
    return (
        "---\napiVersion: apiextensions.k8s.io/v1\nkind: CustomResourceDefinition\n"
        "metadata:\n  name: externalsecrets.external-secrets.io\nspec:\n"
        "  group: external-secrets.io\n  names:\n    kind: ExternalSecret\n"
        f"  scope: Namespaced\n  versions:\n{entries}"
    )


class CheckTest(unittest.TestCase):
    def violations(self, version, served):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary).resolve()
            manifest = root / "infra/charts/ns/app/templates/external-secret.yaml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(
                f"apiVersion: external-secrets.io/{version}\nkind: ExternalSecret\n"
            )
            return check.violations(root, served)

    def test_served_versions_skips_unserved(self):
        served = check.served_versions(crd(("v1", True), ("v1beta1", False)))
        self.assertEqual(served, {("external-secrets.io", "ExternalSecret"): {"v1"}})

    def test_v1beta1_against_a_chart_serving_only_v1_fails(self):
        found = self.violations("v1beta1", check.served_versions(crd(("v1", True))))
        self.assertEqual(len(found), 1)
        self.assertIn("external-secrets.io/v1beta1", found[0])

    def test_served_version_passes(self):
        served = check.served_versions(crd(("v1", True), ("v1beta1", True)))
        self.assertEqual(self.violations("v1", served), [])
        self.assertEqual(self.violations("v1beta1", served), [])


if __name__ == "__main__":
    unittest.main()
