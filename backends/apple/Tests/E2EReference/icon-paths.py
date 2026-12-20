"""Emit the SwiftUI twins' SVG paths from the two vendored icon packs."""
import json
import re
from pathlib import Path

ICONS = Path(__file__).resolve().parents[4] / "components/icon"
MATERIAL = """inbox imageAlbum viewGallery cog pencil calendarToday calendarClock flag
bellAlert check formatListBulleted plus circleOutline album account checkCircle heart home
information star gestureTapButton formTextbox tune numeric toggleSwitch textBoxOutline gauge""".split()
LUCIDE = ["house", "user", "settings", "heart", "star"]


def lucide_path(nodes):
    for kind, fields in nodes:
        if kind == "path":
            yield fields["d"]
        elif kind == "circle":
            x, y, r = (float(fields[key]) for key in ("cx", "cy", "r"))
            arc = f"A{r} {r} 0 0 1"
            yield f"M{x-r} {y} {arc} {x+r} {y} {arc} {x-r} {y}Z"
        else:
            raise ValueError(f"unsupported Lucide node: {kind}")


def emit(name, paths):
    print(f"enum {name}: String {{")
    for key, path in paths.items():
        print(f"  case {key} = {json.dumps(path)}")
    print("}")


if __name__ == "__main__":
    source = (ICONS / "material/data/mdi-7.4.47.js").read_text(encoding="utf-8")
    material = dict(re.findall(r'^export var mdi(\w+) = "([^"]+)";', source, re.MULTILINE))
    emit("MaterialIcon", {key: material[key[0].upper() + key[1:]] for key in MATERIAL})
    lucide = json.loads((ICONS / "lucide/data/lucide-0.562.0-icon-nodes.json").read_text(encoding="utf-8"))
    emit("LucideIcon", {key: " ".join(lucide_path(lucide[key])) for key in LUCIDE})
