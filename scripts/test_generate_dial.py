import ast
import copy
import json
import math
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import generate_dial as dial


SOURCE = dial.SPEC_PATH.read_bytes()
SPEC = json.loads(SOURCE)
READOUT_TOP = 0.35
READOUT_BOTTOM = 0.62


def channels(color):
    return [int(color[index:index + 2], 16) / 255 for index in (1, 3, 5)]


def luminance(rgb):
    linear = [c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4 for c in rgb]
    return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]


def contrast(first, second):
    high, low = sorted((luminance(first), luminance(second)), reverse=True)
    return (high + 0.05) / (low + 0.05)


def sky_at(stops, offset):
    if offset >= stops[-1][0]:
        return channels(stops[-1][1])
    for (start, first), (end, second) in zip(stops, stops[1:]):
        if start <= offset <= end:
            share = (offset - start) / (end - start)
            return [a + (b - a) * share for a, b in zip(channels(first), channels(second))]
    raise AssertionError(offset)


class DialSpecTest(unittest.TestCase):
    def test_every_theme_keeps_its_readout_legible(self):
        for name, theme in SPEC["themes"].items():
            for step in range(11):
                offset = READOUT_TOP + (READOUT_BOTTOM - READOUT_TOP) * step / 10
                backdrop = sky_at(theme["sky"], offset)
                with self.subTest(theme=name, offset=round(offset, 3)):
                    self.assertGreaterEqual(contrast(channels(theme["label"]), backdrop), 4.5)
                    self.assertGreaterEqual(contrast(channels(theme["digits"]), backdrop), 4.5)

    def test_every_theme_separates_ring_and_page_colors(self):
        for name, theme in SPEC["themes"].items():
            with self.subTest(theme=name):
                self.assertGreaterEqual(contrast(channels(theme["ring"]), channels(theme["ringTrack"])), 3)
                for ink in ("text", "secondaryText"):
                    for paper in ("page", "surface"):
                        self.assertGreaterEqual(contrast(channels(theme[ink]), channels(theme[paper])), 4.5)

    def test_ticks_stay_inside_the_ring(self):
        ring, ticks = SPEC["ring"], SPEC["ticks"]
        self.assertAlmostEqual(ring["radius"] + ring["width"] / 2, 50)
        self.assertLess(ticks["outerRadius"] + ticks["width"] / 2, ring["radius"] - ring["width"] / 2)
        self.assertGreater(ticks["majorLength"], ticks["minorLength"])

    def test_the_sun_stays_on_the_dial(self):
        orbit, light = SPEC["orbit"], SPEC["light"]
        for position in (-1, 0, 1):
            rise = orbit["topRise"] - orbit["sideDrop"] * position ** 2
            distance = math.hypot(orbit["reachX"] * position, rise)
            self.assertLess(distance + light["sunRadius"], SPEC["ticks"]["outerRadius"])


class GeneratorTest(unittest.TestCase):
    def test_every_client_carries_the_digest_and_every_constant(self):
        digest = dial.hashlib.sha256(SOURCE).hexdigest()
        for client in dial.CLIENTS:
            text = dial.generate(client, SOURCE)
            with self.subTest(client=client):
                self.assertIn(digest, text)
                self.assertIn(dial.NOTICE, text)
        kotlin, swift = dial.generate("android", SOURCE), dial.generate("apple", SOURCE)
        for name, _ in dial.constants(SPEC):
            self.assertIn(f"    val {name} = ", kotlin)
            self.assertIn(f"    static let {name}: ", swift)

    def test_python_output_holds_the_same_values(self):
        module = {}
        text = dial.generate("desktop", SOURCE)
        ast.parse(text)
        exec(text, {"__name__": "dial_spec"} | module, module)
        self.assertEqual(module["FOCUS"].snow_opacity, 0.94)
        self.assertEqual(module["DUSK"].sky, tuple(map(tuple, SPEC["themes"]["dusk"]["sky"])))
        self.assertEqual(module["LAND_SUMMIT"], tuple(map(tuple, SPEC["land"]["summit"])))
        self.assertEqual(module["LIGHT_MOON"][0], ("M", (1, -4)))
        self.assertEqual(module["LIGHT_MOON"][-1], ("Z", ()))

    def assert_refused(self, section, name, value):
        spec = copy.deepcopy(SPEC)
        spec[section][name] = value
        for client in dial.CLIENTS:
            with self.subTest(client=client, section=section, name=name, value=value):
                with self.assertRaises(dial.SpecError):
                    dial.generate(client, json.dumps(spec).encode())

    def test_bad_versions_paths_colors_and_numbers_are_refused(self):
        with self.assertRaises(dial.SpecError):
            dial.generate("desktop", json.dumps(SPEC | {"version": 2}).encode())
        for path in ("M 1 C 2 3 Z", "M .5 -.5 Z", "M 1 2 L 3 4 Z", "1 2 Z", "M 9007199254740992 0 Z", ""):
            self.assert_refused("light", "moon", path)
        for color in ("#zzzzzz", "#FFFFFF", "#fff", "M 1 2 Z", 3):
            self.assert_refused("brand", "platform", color)
        for value in (math.nan, math.inf, 2**53, True, None, {}):
            self.assert_refused("ring", "radius", value)
        self.assert_refused("land", "summit", [[89, 53], [94, 2**53]])
        self.assert_refused("transition", "twilightSky", [[0, "#164b84"], [1, "#zzzzzz"]])

    def test_themes_keep_the_same_fields_and_kinds(self):
        dusk = SPEC["themes"]["dusk"]
        missing = {name: value for name, value in dusk.items() if name != "ring"}
        reordered = dict(reversed(dusk.items()))
        fewer_stops = dusk | {"sky": dusk["sky"][:2]}
        for theme in (missing, reordered, fewer_stops, dusk | {"snowOpacity": "#ffffff"}, dusk | {"snowOpacity": math.nan}):
            self.assert_refused("themes", "dusk", theme)

    def test_a_theme_holds_no_path_even_when_every_theme_does(self):
        spec = copy.deepcopy(SPEC)
        for theme in spec["themes"].values():
            theme["ring"] = "M 1 2 Z"
        with self.assertRaises(dial.SpecError):
            dial.generate("web-css", json.dumps(spec).encode())

    def test_check_mode_reports_a_stale_file(self):
        script = Path(dial.__file__)
        with tempfile.TemporaryDirectory() as folder:
            output = Path(folder) / "dial_spec.py"
            command = [sys.executable, str(script), "desktop", str(output)]
            self.assertEqual(subprocess.run(command, check=False).returncode, 0)
            self.assertEqual(subprocess.run([*command, "--check"], check=False).returncode, 0)
            output.write_text("changed", encoding="utf-8")
            stale = subprocess.run([*command, "--check"], check=False, capture_output=True, text=True)
            self.assertEqual(stale.returncode, 1)
            self.assertIn("does not match", stale.stderr)


if __name__ == "__main__":
    unittest.main()
