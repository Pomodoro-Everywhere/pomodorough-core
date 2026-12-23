# Dial definition

`dial/dial-v1.json` is the only definition of the Pomodorough dial and the brand
colours. Each client keeps a generated file and draws from it.

| Client | Command, run from this repository |
| --- | --- |
| Web script | `python3 scripts/generate_dial.py web-js <server>/web/dial-spec.js` |
| Web styles | `python3 scripts/generate_dial.py web-css <server>/web/dial-spec.css` |
| Desktop | `python3 scripts/generate_dial.py desktop <desktop>/src/pomodorough/dial_spec.py` |
| Android | `python3 scripts/generate_dial.py android <android>/app/src/main/java/me/egigoka/pomodorough/ui/DialSpec.kt` |
| Apple | `python3 scripts/generate_dial.py apple <apple>/Sources/Views/DialSpec.swift` |

Add `--check` to compare a file without writing it. Each generated file holds the
SHA-256 of the JSON, and each client pins that value in a test.

## Drawing rules

- Coordinates use a square of 100 units with the origin at the top left. The dial
  disc has its centre at 50, 50 and a radius of 50.
- Draw in this order: sky, clouds or stars, sun or moon, peaks, snow (`landIceField`
  and `landSummit`), valley, foothills, rim, ticks, ring track, ring.
- `light.moon` uses the centre of the moon as its origin. Clouds are absolute.
- Position on the arc: `p = 2 * progress - 1`, `x = centerX + reachX * p`,
  `y = centerY - topRise + sideDrop * p * p`.
- A dial has one tick for each started minute of the plan. A tick over land uses
  `tickOnLand`: its middle is at or below `landFromY`, or at or below `eastLandFromY`
  in the right half.
- The `dusk` theme belongs to a focus session that runs past its plan. The ring then
  draws a second lap over a full `ringTrack` circle.
- `page`, `surface`, `text` and `secondaryText` colour the screen around the dial.

Text over the sky keeps a contrast of at least 4.5:1 between 35 and 62 units from the
top. `scripts/test_generate_dial.py` checks this for each theme.
