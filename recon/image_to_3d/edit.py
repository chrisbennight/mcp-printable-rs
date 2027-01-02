"""Changes to a finished plan. Each one returns a new print and leaves the given one as it is.

A section is a stretch of layers with one filament. Sections are numbered
from 1 at the bottom, in the plan as the earlier changes left it.
"""

from __future__ import annotations

import numpy as np
from skimage.color import deltaE_ciede2000, lab2rgb, rgb2lab
from skimage.draw import polygon

from .filaments import named, words
from .picker import group


def apply(job, printed, change: dict):
    return {"swap": _swap, "move": _move, "thickness": _thickness, "recolor": _recolor,
            "plan_again": _plan_again}[change["edit"]](job, printed, change)


def _section(printed, number: int) -> slice:
    """The layers of a section."""
    ends = np.cumsum([layers for _, layers in printed.plan.runs]).tolist()
    if not 1 <= number <= len(ends):
        raise ValueError(f"the plan has sections 1 to {len(ends)}, so there is no section {number}")
    return slice([0, *ends][number - 1], ends[number - 1])


def _filament(job, printed, name: str) -> int:
    """The filament of the plan that a name stands for."""
    used = list(dict.fromkeys(printed.spools.tolist()))
    rows = [job.rows[i] for i in used]
    hits = named(name, rows, job.material) or [i for i, row in enumerate(rows) if words(name) <= words(row["name"])]
    if len(hits) != 1:
        raise ValueError(f"{name!r} must name one filament of the plan: "
                         + "; ".join(row["name"] for row in rows))
    return used[hits[0]]


def _thin(job, heights: np.ndarray) -> np.ndarray:
    """How many layers of the smallest height make up each layer. The first has its own height."""
    return np.r_[1, np.rint(heights[1:] / job.params["layer_height"]).astype(int).clip(1)]


def _swap(job, printed, change):
    """Print another filament in place of one. Every cell keeps its height."""
    replaced = np.zeros(len(printed.spools), dtype=bool)
    if "section" in change:
        replaced[_section(printed, change["section"])] = True
    else:
        replaced = printed.spools == _filament(job, printed, change["filament"])
    spool = change["with"] | {"name": change["with"]["name"].strip()}
    if "color" not in spool and "measured" not in spool:
        hits = named(spool["name"], job.rows, job.material)
        if len(hits) == 1:
            spool = job.given[hits[0]] | spool | {"name": job.given[hits[0]]["name"]}
    names = [job.library[s].name for s in printed.spools]
    others = {name for name, gone in zip(names, replaced) if not gone}
    given = []
    for other in job.given:
        # A tray or file position holds one filament, so the new one takes the place of the old.
        shared = [key for key in ("slot", "mapping_id") if key in spool and other.get(key) == spool[key]]
        if shared and other["name"] in others - {spool["name"]}:
            raise ValueError(f"{shared[0]} {spool[shared[0]]} holds {other['name']}, which the plan still uses")
        if other["name"] in others and other["name"].strip() == spool["name"].strip() and any(
                other.get(key) != spool.get(key) for key in ("color", "td", "measured", "filament_id")):
            raise ValueError(f"another section still uses {other['name']}, so give the new filament another name")
        if not shared and other["name"].strip() != spool["name"].strip():
            given.append(other)
    job.use([*given, spool])
    return type(printed)(job.index(spool["name"] if gone else name for name, gone in zip(names, replaced)),
                         printed.heights, printed.height)


def _stack(job, sections: list[tuple[int, float]]):
    """Print sections of these thicknesses, with the height for every cell that suits the picture best."""
    layer = job.params["layer_height"]
    if not sections:
        raise ValueError("the plan needs at least one section")
    layers = [max(1, round(mm / layer)) for _, mm in sections]
    layers[0] = 1 + max(0, round((sections[0][1] - job.first_layer) / layer))
    job.check_reach(job.first_layer + (sum(layers) - 1) * layer)
    return job.fit(np.repeat([spool for spool, _ in sections], layers))


def _sections(printed) -> list[tuple[int, float]]:
    return [(spool, float(printed.heights[_section(printed, i)].sum()))
            for i, (spool, _) in enumerate(printed.plan.runs, 1)]


def _move(job, printed, change):
    """Put a section in another place."""
    sections = _sections(printed)
    for number in (change["section"], change["to"]):
        _section(printed, number)
    sections.insert(change["to"] - 1, sections.pop(change["section"] - 1))
    return _stack(job, sections)


def _thickness(job, printed, change):
    """Make a section thicker or thinner. One without thickness goes."""
    sections, at = _sections(printed), change["section"] - 1
    _section(printed, change["section"])
    spool, mm = sections[at]
    mm = change["thickness_mm"] if "thickness_mm" in change else mm + change["add_layers"] * job.params["layer_height"]
    sections[at:at + 1] = [(spool, mm)] if mm > 1e-6 else []
    return _stack(job, sections)


def _recolor(job, printed, change):
    """Give part of the picture another colour, and its cells new heights. The other cells keep theirs."""
    picture = job.picture
    inside = np.ones(picture.drawn.shape, dtype=bool)
    if "area" in change:
        rows, cols = inside.shape
        corners = np.array(change["area"])
        if len(corners) == 2:
            (left, top), (right, bottom) = corners
            corners = np.array([(left, top), (right, top), (right, bottom), (left, bottom)])
        x, y = (corners * [cols, rows] - 0.5).T  # cell 0 has its centre half a cell from the edge
        inside[:] = False
        inside[polygon(y, x, inside.shape)] = True
    if "like" in change:
        like = np.broadcast_to(_lab(change["like"]), picture.lab.shape)
        inside &= deltaE_ciede2000(picture.lab, like) <= change["tolerance"]
    if not inside.any():
        raise ValueError("nothing in this part of the picture has a colour like that")
    # Move every colour by the same amount, so that shading stays.
    lab = picture.lab[inside]
    cells = picture.cells.copy()
    cells[inside] = np.rint(lab2rgb(lab + _lab(change["color"]) - np.median(lab, axis=0)).clip(0, 1) * 255)
    job.picture = type(picture)(cells, picture.line_width)
    layers = _thin(job, printed.heights)
    keep = np.where(inside, -1, (np.cumsum(layers) - 1)[printed.height])
    return job.fit(np.repeat(printed.spools, layers), keep=keep)


def _lab(color: str) -> np.ndarray:
    return rgb2lab(np.array(list(bytes.fromhex(color.lstrip("#")[:6]))) / 255)


def _plan_again(job, printed, change):
    """Choose everything again except what must stay."""
    names = [job.library[s].name for s in printed.spools]
    layers = np.repeat(names, _thin(job, printed.heights))
    starts = np.cumsum(np.r_[0, _thin(job, printed.heights)])
    fixed = np.zeros(len(layers), dtype=bool)
    for number in change.get("keep_sections", []):
        section = _section(printed, number)
        fixed[starts[section.start]:starts[section.stop]] = True
    required = {*layers[fixed].tolist(), *job.require(change.get("keep_filaments", []))}
    # What the request required stays required, unless a swap has removed it.
    required |= {job.rows[i]["name"] for name in job.params.get("require", [])
                 for i in named(name, job.rows, job.material)} & set(names)
    job.exclude(change.get("exclude", []))
    job.params = job.params | {k: change[k] for k in ("max_colors", "max_swaps") if k in change}
    job.params["max_height_mm"] = max(job.params["max_height_mm"], float(job.thickness(len(layers)).sum()))
    limits, most = job.limits()
    known, locked, highest, keep = [], None, 0.0, None
    if set(names) <= {row["name"] for row in job.rows}:
        known = [group(job.index([*layers, *[layers[-1]] * (most - len(layers))]))]
    if fixed.any():
        locked = np.full(most, -1)
        locked[:len(layers)][fixed] = job.index(layers[fixed])
        # A section is only as high as the cells that reach its top.
        top = np.flatnonzero(fixed)[-1]
        highest = float(job.thickness(top + 1).sum())
        keep = np.where(starts[1:][printed.height] > top, top, -1)
    # Look further only if the best plan would not show a filament that must stay. Every plan has the
    # kept sections, so at last look for one whose colours do not need them.
    for shown, count in ((required, 1), (required, 5), (required - {*layers[fixed].tolist()}, 5)):
        _, found = job.search(**limits, required=shown, count=count, locked=locked, known=known)
        for candidate in found:
            for cells in (None, keep) if fixed.any() else (None,):
                again = job.fit(candidate.plan.layer_spools(), required, cells)
                if set(job.index(required)) <= set(again.spools) and again.heights.sum() > highest - 1e-6:
                    return again
    raise ValueError("no plan within these limits shows everything that must stay")
