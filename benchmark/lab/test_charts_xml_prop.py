#!/usr/bin/env python3
"""Property test for Bug #11 (055ff8f): generated SVG charts must always be
well-formed XML for arbitrary Unicode strings containing <, >, &, ", '."""
import random
import sys
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import charts


class ChartsXmlPropertyTest(unittest.TestCase):
    def test_svg_xml_escaping_property(self):
        rng = random.Random(0x055FF8F)
        alphabet = list('abcXYZ012345<>&"\' \t한글🚀')

        def rand_str(n):
            return "".join(rng.choice(alphabet) for _ in range(n))

        for case in range(120):
            title = rand_str(rng.randint(1, 40))
            note = rand_str(rng.randint(0, 60))
            groups = []
            for _ in range(rng.randint(1, 4)):
                label = rand_str(rng.randint(1, 25))
                vals = {
                    tool: round(rng.uniform(0.5, 100.0), 2)
                    for tool in rng.sample(charts.ORDER, rng.randint(1, len(charts.ORDER)))
                }
                groups.append((label, vals))
            missing = rand_str(rng.randint(1, 10))
            out = charts.svg(
                title=title,
                note=note,
                groups=groups,
                fmt=lambda v: f"{v:.1f} <units & \"ok\">",
                higher=bool(case % 2),
                missing=missing,
            )
            self.assertIsNotNone(out)
            # Must parse cleanly as strict XML with zero entity errors
            root = ET.fromstring(out)
            self.assertEqual(root.tag.split("}")[-1], "svg")
            # Every group label and title must round-trip in parsed text nodes
            texts = [el.text for el in root.iter() if el.text is not None]
            self.assertIn(title, texts, f"case {case}: title did not round-trip")
            for label, _ in groups:
                self.assertIn(label, texts, f"case {case}: label did not round-trip")


if __name__ == "__main__":
    unittest.main()
