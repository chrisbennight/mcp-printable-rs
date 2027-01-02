"""Build image_to_3d/filaments.json, and compare the colour models with photographed plates.

Run by a maintainer, never when the server is built or run:

    python3 recon/build_filament_table.py [listing.json]

The optional file holds rows collected from the 3dfilamentprofiles.com pages,
which offer no download. Without it, that source's values are kept from the
current table. Everything else is fetched. Values a person measured are
entered in a request and are never written here.
"""

import json
import re
import sys
import urllib.request
from datetime import date
from pathlib import Path
from statistics import median

import numpy as np
from scipy.optimize import least_squares
from skimage.color import deltaE_ciede2000, lab2rgb, rgb2lab

from image_to_3d.filaments import TABLE, advertised_solid, estimate_absorption, title, words
from image_to_3d.picker import Spool, StackModel, to_linear

PLATES = "https://raw.githubusercontent.com/Neroued/ChromaPrint3D/b933179316ce392e794b5507181f9b75e3d0d35e/data/dbs/PLA/BambuLab/"
PLATE_NAMES = ("CMYW_008_5L", "RYBW_008_5L", "RYBWCMKG_008_5L_001", "RYBWCMKG_004_10L_001")
ORCA = "https://raw.githubusercontent.com/chrisbennight/OrcaSlicer/79d61e47701cf6517c4b1437a6a229a4140a6722/resources/profiles/BBL/filament/filaments_color_codes.json"
SWATCHES = "https://filamentcolors.xyz/api/swatch/?manufacturer__name=Bambu%20Lab&page_size=100"
# The plates name these colours without a code.
PLATE_CODES = {"White": "10100", "Black": "10101", "Red": "10200", "Magenta": "10202",
               "Yellow": "10400", "Bambu Green": "10501", "Blue": "10601", "Cyan": "10603"}
OPAQUE = 90.0  # Absorption per mm beyond which one layer already hides what is below.


def fetch(url: str):
    request = urllib.request.Request(url, headers={"User-Agent": "filament-table-builder"})
    with urllib.request.urlopen(request, timeout=60) as response:
        return json.load(response)


def sources(listing: dict) -> dict:
    """In the order their colours are preferred."""
    today = date.today().isoformat()
    return {
        "orca": {"name": "OrcaSlicer filament colour codes", "url": ORCA, "retrieved": today,
                 "method": "Bambu Lab's advertised colours and codes; not measurements", "measured": None},
        "swatches": {"name": "filamentcolors.xyz", "url": "https://filamentcolors.xyz/swatch/{ref}", "retrieved": today,
                     "method": "Colour of a printed swatch read with a colorimeter; td as shown on the site, "
                               "method not stated", "measured": "unknown; each value has its publication date"},
        "listing": {"name": "3D Filament Profiles", "url": "https://3dfilamentprofiles.com/filament/details/{ref}",
                    "retrieved": listing["retrieved"], "method": "Community listing; how td was measured is not stated",
                    "measured": "unknown"},
        "plates": {"name": "ChromaPrint3D calibration plates", "url": PLATES, "retrieved": today,
                   "method": "Solid colour (linear RGB) and absorption (per mm) fitted to the photographed "
                             "patches of four plates: " + ", ".join(PLATE_NAMES), "measured": "unknown",
                   "conditions": {"layer_mm": [0.04, 0.08], "stack_mm": 0.4, "base": "10 layers of white", "base_mm": 0.4,
                                  "line_width_mm": 0.42, "nozzle_mm": 0.4}},
    }


def merge(listing: list[dict], orca: list[dict], swatches: list[dict]) -> list[dict]:
    """One entry per filament, each holding every source's value."""
    # Clear filaments are listed as fully transparent black, which is no colour.
    entries = [{"brand": "Bambu Lab", "line": o["fila_type"], "color": o["fila_color_name"]["en"],
                "code": o["fila_color_code"],
                "values": [{"source": "orca", "colors": [c[:7].upper() for c in o["fila_color"]]}]
                if o["fila_color"] != ["#00000000"] else []} for o in orca]

    def add(line, color, code, value, same):
        entry = next((e for e in entries if same(e)), None)
        if entry is None:
            entry = {"brand": "Bambu Lab", "line": line, "color": color, **({"code": code} if code else {}), "values": []}
            entries.append(entry)
        entry["values"].append(value)

    for row in listing:
        # A code printed beside a filament of another material is a listing mistake.
        known = next((e for e in entries if e.get("code") == row["code"]), None)
        mistaken = known and row["line"].split()[0] not in known["line"] and "Support" not in known["line"]
        code = None if mistaken else row["code"]
        add(row["line"], row["color"], code, row["value"],
            lambda e: e["code"] == code if code and "code" in e else
            not code and words(e["line"] + " " + e["color"]) == words(row["line"] + " " + row["color"]))
    for s in swatches:
        line = re.sub("Carbon Fiber", "CF", s["filament_type"]["name"]).replace("TPU / TPE", "TPU")
        color = s["color_name"]
        name = words(f"{line} {color}".replace("PLA/CF", "CF"))
        value = {"source": "swatches", "colors": ["#" + s["hex_color"].upper()], "ref": s["id"],
                 "published": s["date_published"][:10], **({"td": s["td"]} if s["td"] else {})}
        add(line, color, None, value,
            lambda e: words(e["line"] + " " + e["color"]) in (name, name | {"basic"}))
    return entries


def listing_rows(table: dict) -> list[dict]:
    """This source's rows from the current table."""
    return [{"line": e["line"], "color": e["color"], "code": e.get("code"), "value": v}
            for e in table["filaments"] for v in e["values"] if v["source"] == "listing"]


def read_listing(path: Path) -> tuple[dict, list[dict]]:
    data = json.loads(path.read_text(encoding="utf-8"))
    rows = []
    for e in data["entries"]:
        if "Lithophane Bundle" in e["type"] + e["color"]:
            continue  # A set of other filaments.
        code = re.search(r"\(\s*(\d+)\)", e["color"])
        rows.append({"line": f"{e['material']} {e['type']}", "color": re.sub(r"\s*\(\s*\d+\)", "", e["color"]),
                     "code": code and code[1],
                     "value": {"source": "listing", "colors": [c.upper() for c in e["hex"]],
                               "ref": int(e["detail"].rsplit("/", 1)[1]), **({"td": e["td_mm"]} if e["td_mm"] else {})}})
    return data["source"], rows


class Plate:
    def __init__(self, name: str):
        data = fetch(f"{PLATES}{name}.json")
        codes = [PLATE_CODES[p["color"]] for p in data["palette"]]
        self.name = name
        self.layers = np.array([[codes[i] for i in e["recipe"]] for e in data["entries"]])[:, ::-1]
        self.height = np.full(self.layers.shape[1], data["layer_height_mm"])
        self.lab = np.array([e["lab"] for e in data["entries"]])

    def white(self) -> np.ndarray | None:
        plain = (self.layers == PLATE_CODES["White"]).all(axis=1)
        return to_linear(lab2rgb(self.lab[plain]))[0] if plain.any() else None

    def predict(self, spools: dict[str, Spool], base=StackModel.base) -> np.ndarray:
        order = list(spools)
        model = StackModel(list(spools.values()))
        model.base = base
        index = np.vectorize(order.index)(self.layers)
        return rgb2lab(model.tables(index, self.height)[:, -1])

    def errors(self, spools, base=StackModel.base) -> np.ndarray:
        return deltaE_ciede2000(self.predict(spools, base), self.lab)


def blended(values: dict[str, tuple]) -> dict[str, Spool]:
    return {code: Spool(code, "", 0, tuple(solid), tuple(rate)) for code, (solid, rate) in values.items()}


def fit(plates: list[Plate], base) -> dict[str, tuple]:
    """Solid colour and absorption of each filament. White's solid colour is the plates' plain white."""
    codes = sorted({c for p in plates for c in np.unique(p.layers)})

    def unpack(x):
        x = x.reshape(-1, 6)
        return {c: (base if c == PLATE_CODES["White"] else 1 / (1 + np.exp(-row[:3])), np.exp(row[3:]))
                for c, row in zip(codes, x)}

    def residuals(x):
        spools = blended(unpack(x))
        # The weak pull to the start settles values the plates cannot show, such as an opaque channel's.
        return np.concatenate([(p.predict(spools, base) - p.lab).ravel() for p in plates] + [0.02 * (x - start)])

    start = np.tile([-1.0] * 3 + [2.0] * 3, len(codes))
    bounds = (-9, np.tile([9.0] * 3 + [np.log(OPAQUE)] * 3, len(codes)))
    return unpack(least_squares(residuals, start, loss="soft_l1", f_scale=3.0, bounds=bounds).x)


def fit_estimate(values: dict[str, tuple], advertised: dict[str, Spool]) -> dict:
    """Absorption from an advertised colour and td. Black is opaque, which fixes no number."""
    codes = [c for c in values if c != PLATE_CODES["Black"]]
    typical = float(np.exp(np.mean([np.log(advertised[c].td_mm) for c in codes])))
    plain = {"intercept": 0.0, "slope": 1.0, "td": typical}
    q = np.concatenate([np.log(estimate_absorption(advertised_solid(advertised[c].hex_color), None, plain))
                        for c in codes])
    target = np.concatenate([np.log(values[c][1]) + 0.5 * np.log(advertised[c].td_mm / typical) for c in codes])
    slope, intercept = np.polyfit(q, target, 1)
    return {"intercept": round(float(intercept), 3), "slope": round(float(slope), 3), "td": round(typical, 2)}


def compare(plates: list[Plate], values: dict[str, tuple], advertised: dict[str, Spool]) -> None:
    """Print mean colour errors (dE2000), keeping fitted and left-out plates apart."""
    def white(chosen):
        return np.mean([w for p in chosen if (w := p.white()) is not None], axis=0)

    def estimated(codes):
        """Estimate these filaments, each with a formula that has not seen it."""
        result = dict(values)
        for code in codes:
            formula = fit_estimate({c: v for c, v in values.items() if c != code}, advertised)
            solid = advertised_solid(advertised[code].hex_color)
            result[code] = solid, estimate_absorption(solid, advertised[code].td_mm, formula)
        return blended(result)

    cases = {"white measured": set(values) - {PLATE_CODES["White"]},
             "black measured": set(values) - {PLATE_CODES["Black"]}, "none measured": set(values)}
    print(f"{'mean dE2000':24}{'td formula':>12}{'fitted':>12}{'left out':>12}" + "".join(f"{c:>18}" for c in cases))
    for plate in plates:
        others = [p for p in plates if p is not plate]
        row = [plate.errors(advertised), plate.errors(blended(values)),
               plate.errors(blended(fit(others, white(others))), white(others))]
        print(f"{plate.name:24}" + "".join(f"{e.mean():12.1f}" for e in row)
              + "".join(f"{plate.errors(estimated(codes)).mean():18.1f}" for codes in cases.values()))
    print("\nStacks containing one filament estimated from its advertised colour and td, the rest fitted:")
    for code, spool in advertised.items():
        has = [(p.layers == code).any(axis=1) for p in plates]
        new = np.concatenate([p.errors(estimated([code]))[m] for p, m in zip(plates, has)]).mean()
        old = np.concatenate([p.errors(advertised)[m] for p, m in zip(plates, has)]).mean()
        print(f"  {spool.name:36}{new:6.1f}   td formula {old:5.1f}")


def main() -> None:
    if len(sys.argv) > 1:
        listing_source, listing = read_listing(Path(sys.argv[1]))
    else:
        current = json.loads(TABLE.read_text(encoding="utf-8"))
        listing_source, listing = current["sources"]["listing"], listing_rows(current)
    swatches, url = [], SWATCHES
    while url:
        page = fetch(url)
        swatches, url = swatches + page["results"], page["next"]
    orca = fetch(ORCA)["data"]
    entries = merge(listing, orca, swatches)

    plates = [Plate(name) for name in PLATE_NAMES]
    values = fit(plates, np.array(StackModel.base))
    by_code = {e["code"]: e for e in entries if "code" in e}
    advertised = {c: Spool(title(by_code[c]), by_code[c]["values"][0]["colors"][0],
                           median(v["td"] for v in by_code[c]["values"] if "td" in v))
                  for c in values}
    compare(plates, values, advertised)

    for code, (solid, rate) in values.items():
        by_code[code]["values"].append({"source": "plates", "solid": [round(float(x), 3) for x in solid],
                                        "absorption": [round(float(x), 1) for x in rate]})
    header = sources(listing_source)
    for e in entries:
        e["values"].sort(key=lambda v: list(header).index(v["source"]))
    entries.sort(key=lambda e: (e["line"], e.get("code", ""), e["color"]))
    lines = ",\n".join("  " + json.dumps(e, ensure_ascii=False, separators=(",", ":")) for e in entries)
    TABLE.write_text('{"sources": ' + json.dumps(header, indent=1, ensure_ascii=False)
                     + ',\n"estimate": ' + json.dumps(fit_estimate(values, advertised))
                     # The IDs printers report for a spool.
                     + ',\n"lines": ' + json.dumps(dict(sorted({o["fila_id"]: o["fila_type"] for o in orca}.items())))
                     + ',\n"filaments": [\n' + lines + "\n]}\n", encoding="utf-8")
    print(f"\n{len(entries)} filaments written to {TABLE}")


if __name__ == "__main__":
    main()
