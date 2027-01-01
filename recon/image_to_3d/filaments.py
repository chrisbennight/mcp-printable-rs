"""Fill in spool values the request leaves out, and record where each came from.

Entered values come before the table in filaments.json, which
recon/build_filament_table.py writes. Nothing here uses the network.
"""

from __future__ import annotations

import difflib
import json
import re
from pathlib import Path
from statistics import median

import numpy as np

from .picker import Spool, StackModel, to_linear, to_srgb

TABLE = Path(__file__).with_name("filaments.json")
# The product line whose slicer profile each material uses.
SLICED_LINE = {"PLA": "PLA Basic", "PETG": "PETG HF"}


def words(text: str) -> frozenset[str]:
    """Compare names without regard to case, word order, common variants or the word Lab."""
    text = text.lower().replace("grey", "gray").replace("metallic", "metal")
    return frozenset(re.findall(r"\w+\+?", text)) - {"lab"}


def title(entry: dict) -> str:
    name = f"{entry['brand']} {entry['line']} {entry['color']}"
    return f"{name} ({entry['code']})" if "code" in entry else name


def listed_colours(entry: dict) -> set[str]:
    return {c for v in entry["values"] for c in v.get("colors", [])}


def colour_words(entry: dict) -> frozenset[str]:
    """Bambu Green is listed both with and without the brand."""
    return words(entry["color"]) - words(entry["brand"])


def matches(name: str, material: str, entries: list[dict], color: str = "") -> list[dict]:
    """Entries the name can mean, and that list the colour if one is given.

    A code comes first. An exact colour name comes before a partial one, and
    the line being sliced before other lines. When several other lines have
    the exact name, a partial match in the sliced line wins: White is Jade White.
    """
    asked = words(name)
    entries = [e for e in entries if e["line"].startswith(material)]
    agreeing = [e for e in entries if not color or color in listed_colours(e)]
    hits = [e for e in agreeing if e.get("code") in asked]
    if asked and not hits:
        fits = [e for e in agreeing if asked <= words(e["line"]) | colour_words(e) | words(e["brand"])]
        exact = [e for e in fits if colour_words(e) <= asked]

        def sliced(group: list[dict]) -> list[dict]:
            return [e for e in group if words(e["line"]) == words(SLICED_LINE[material])]

        hits = sliced(exact) or (exact if len(exact) == 1 else sliced(fits)) or exact or fits
    # One filament can be listed under two codes. Keep the entry with more
    # values, unless the two list different transmission distances.
    def same(a: dict, b: dict) -> bool:
        td_a, td_b = ({v["td"] for v in e["values"] if "td" in v} for e in (a, b))
        return ((a["brand"], a["line"], colour_words(a)) == (b["brand"], b["line"], colour_words(b))
                and bool(listed_colours(a) & listed_colours(b)) and (td_a == td_b or not td_a or not td_b))

    best = [max((e for e in entries if same(e, hit)), key=lambda e: len(e["values"])) for hit in hits]
    return [e for i, e in enumerate(best) if e not in best[:i]]


def find(name: str, material: str, entries: list[dict]) -> dict:
    """The one entry a name alone stands for."""
    hits = matches(name, material, entries)
    if len(hits) == 1:
        return hits[0]
    if hits:
        raise ValueError(f"{name!r} matches {len(hits)} {material} filaments. Use one of these codes or full names, "
                         "or give a color: " + "; ".join(title(e) for e in hits))
    names = [title(e) for e in entries if e["line"].startswith(material)]
    close = difflib.get_close_matches(f"Bambu Lab {SLICED_LINE[material]} {name}", names, n=5, cutoff=0)
    raise ValueError(f"{name!r} matches no {material} filament in the table. Give a color, or use a code or name "
                     "from the table. The closest are: " + "; ".join(close))


def advertised_solid(color: str) -> np.ndarray:
    return to_linear(np.frombuffer(bytes.fromhex(color[1:]), np.uint8) / 255)


def estimate_absorption(solid: np.ndarray, td: float | None, fit: dict) -> np.ndarray:
    """Darker channels absorb more. Listed transmission distances disagree, so
    they move the estimate by their square root rather than in proportion."""
    q = np.log(-np.log(np.clip(solid, 0.003, 0.97)))
    return np.exp(fit["intercept"] + fit["slope"] * q) * (fit["td"] / (td or fit["td"])) ** 0.5


def resolve(filaments: list[dict], material: str, color_model: str) -> tuple[list[Spool], dict]:
    """Complete every spool and choose the colour model: blended layers when any spool has measured values."""
    table = json.loads(TABLE.read_text(encoding="utf-8"))
    entries, sources = table["filaments"], table["sources"]

    def cite(value: dict) -> str:
        source = sources[value["source"]]
        return f"{source['name']}, retrieved {source['retrieved']}"

    spools, rows, notes = [], [], []
    any_measured = replaced = False
    for given in filaments:
        name, color = given["name"], given.get("color", "").upper()
        agreeing = matches(name, material, entries, color) if color else []
        if color:
            # A label may belong to any brand. It is a table entry only if the
            # colour agrees, or the label is its code or full name. A filament
            # with several colours may be planned with any colour between them.
            hits = matches(name, material, entries)
            coded = any(e.get("code") in words(name) for e in entries)
            same = agreeing or [e for e in hits if coded or any(len(v.get("colors", [])) > 1 for v in e["values"])
                                or words(name) == words(f"{e['brand']} {e['line']} {e['color']}")]
            entry = same[0] if len(same) == 1 else None
            similar = entry or (hits[0] if len(hits) == 1 else None)
            if len(same) > 1 and "td" not in given:
                notes.append(f"{name}: no td is used from the table, because the name and color match "
                             + "; ".join(title(e) for e in same) + ". Use one of these codes or give a td.")
        elif "measured" in given:
            hits = matches(name, material, entries)
            entry = similar = hits[0] if len(hits) == 1 else None
        else:
            entry = similar = find(name, material, entries)
        values = entry["values"] if entry else []
        measured = next((v for v in similar["values"] if "solid" in v), None) if similar else None

        row = {"name": name, "filament": title(entry) if entry else None, "color_source": "entered"}
        if not color:
            value = next((v for v in values if "colors" in v), None)
            if value and len(value["colors"]) == 1:
                color, row["color_source"] = value["colors"][0], cite(value)
            elif "measured" in given:
                srgb = np.rint(to_srgb(np.array(given["measured"]["solid"])) * 255).astype(np.uint8)
                color, row["color_source"] = f"#{srgb.tobytes().hex().upper()}", "entered solid colour"
            else:
                raise ValueError(f"{title(entry)} has several colours ({', '.join(value['colors'])}). "
                                 "Give the color to plan with.")
        row["color"] = color

        tds = [v for v in values if "td" in v]
        if "td" in given:
            td, td_source = given["td"], "entered"
        elif tds:
            td, td_source = median(v["td"] for v in tds), "table: " + "; ".join(
                f"{v['td']:g} mm ({cite(v)})" for v in tds)
        else:
            td, td_source = None, "typical value"

        estimated = False
        if "measured" in given:
            pair, source = given["measured"], "entered"
        elif measured and ("color" not in given or entry and color in listed_colours(entry)):
            pair, source = measured, cite(measured)
        else:
            estimated = True
            solid = advertised_solid(color)
            pair = {"solid": solid, "absorption": estimate_absorption(solid, td, table["estimate"])}
            source = "estimated from the colour" + (f" and td {td:g} mm, {td_source}" if td else "")
            if measured and color_model == "auto":
                replaced = True
                notes.append(f"{name}: the entered color is used instead of the measured values for "
                             f"{title(similar)}. If it is that filament, leave out color to use them.")
        any_measured |= not estimated
        spools.append(Spool(name, color, td or table["estimate"]["td"],
                            tuple(map(float, pair["solid"])), tuple(map(float, pair["absorption"]))))
        rows.append((row, estimated, source, td_source))

    blend = color_model == "auto" and any_measured
    if not blend:
        spools = [Spool(s.name, s.hex_color, s.td_mm) for s in spools]
        if replaced:
            notes.append("No filament in this job has measured values now, so the whole job uses the td formula.")
    for spool, (row, estimated, source, td_source) in zip(spools, rows):
        row |= ({"solid": [round(x, 4) for x in spool.solid], "absorption": [round(x, 2) for x in spool.absorption],
                 "source": source} if blend else {"td": round(spool.td_mm, 2), "source": td_source})
    if blend:
        unused = [f["name"] for f, (_, estimated, *_) in zip(filaments, rows) if "td" in f and not estimated]
        if unused:
            notes.append(f"The entered td had no effect for {', '.join(unused)}, which use measured values. "
                         "Set color_model to td to use it.")
    elif unused := [f["name"] for f in filaments if "measured" in f]:
        notes.append(f"Under color_model td, the entered measured values for {', '.join(unused)} are not used, "
                     "except for a color that neither the request nor the table gives.")
    return spools, {"color_model": "blended_layers" if blend else "td",
                    "filaments": [row for row, *_ in rows], "color_notes": notes}


def outside_measured_conditions(runs, library: list[Spool], thickness: np.ndarray, nozzle: float) -> list[str]:
    """How a plan that uses the table's measured values differs from the plates they came from."""
    table = json.loads(TABLE.read_text(encoding="utf-8"))
    measured = [(tuple(v["solid"]), tuple(v["absorption"])) for e in table["filaments"] for v in e["values"]
                if "solid" in v]
    if not any((library[s].solid, library[s].absorption) in measured for s, _ in runs):
        return []
    plates = table["sources"]["plates"]["conditions"]
    first, count = runs[0]
    white = count if library[first].solid == StackModel.base else 0
    base = thickness[:white].sum()
    used = thickness[:sum(n for _, n in runs)]
    colour = used[white:]
    low, high = plates["layer_mm"]
    reasons = []
    if not white:
        reasons.append(f"The print starts with {library[first].name}; the plates have a white base.")
    elif base < plates["base_mm"] - 1e-6:
        reasons.append(f"The white base is {base:.2f} mm; the plates have at least {plates['base_mm']} mm.")
    if colour.sum() > plates["stack_mm"] + 1e-6:
        reasons.append(f"Colour layers reach {colour.sum():.2f} mm; the plates reach {plates['stack_mm']} mm.")
    if heights := sorted({round(float(t), 3) for t in used if not low - 1e-6 <= t <= high + 1e-6}):
        reasons.append(f"Some layers are {', '.join(map(str, heights))} mm; the plates use {low} and {high} mm.")
    if nozzle != plates["nozzle_mm"]:
        reasons.append(f"The nozzle is {nozzle} mm; the plates were printed with {plates['line_width_mm']} mm lines.")
    return reasons
