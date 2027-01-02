"""Choose filaments, their order and their thicknesses for one picture.

A plan is scored by how far its colours are from the picture's, both where the
picture has most area and in every distinct colour it contains, and by edges it
would print where the picture has none, plus a small cost for each filament and
change. The search builds stacks from the bottom,
keeps the most promising at every filament change, and then improves the best
ones step by step. `pick_plans` does both. Another way to lay out filaments
needs only a function that returns candidates like it.

StackModel predicts the colours. With a solid colour and absorption for each
filament it blends every layer over the ones below. With only transmission
distances it uses Garnet Liu's stacked-filament model, doi:10.31224/7794,
equations 1 to 7. Shared coefficients of that model were fitted on photos of
22 MakerWorld prints with the paper's black coefficient.
"""

from __future__ import annotations

import itertools
from dataclasses import dataclass
from functools import cached_property
from typing import Iterable, Iterator, Sequence

import cv2
import numpy as np
from skimage.color import deltaE_ciede2000, rgb2lab


# CIEDE2000. Joining layers may cost any colour of the picture at most this much; about 2 is just noticeable.
JOIN_LOSS = 1.0
# What a filament change, and a filament, must at least improve the score by.
CHANGE_COST = 0.1
FILAMENT_COST = 0.1
# What an edge that the picture does not have costs: this times the square of the extra difference in Lab,
# which counts up to MOST_EDGE. Small steps in a gradient are hard to see, and beyond that an edge is plain.
EDGE_COST = 0.1
MOST_EDGE = 25
# The slicer's MAXIMUM_EXTRUDER_NUMBER.
MOST_FILAMENTS = 64
# Steps along each side of the sRGB cube for which colour errors are looked up.
CUBE = 65


@dataclass(frozen=True)
class Spool:
    name: str
    hex_color: str
    td_mm: float
    # Linear RGB of a solid block, and absorption per mm in each channel. They
    # are fitted together, so a value from one fit cannot be mixed with another.
    solid: tuple[float, float, float] | None = None
    absorption: tuple[float, float, float] | None = None


@dataclass(frozen=True)
class PlanSettings:
    max_height_mm: float
    layer_mm: float  # the thinnest layer
    first_layer_mm: float
    max_colors: int
    max_swaps: int

    @property
    def max_layers(self) -> int:
        return 1 + int((self.max_height_mm - self.first_layer_mm) / self.layer_mm + 1e-6)

    def thickness(self) -> np.ndarray:
        t = np.full(self.max_layers, self.layer_mm)
        t[0] = self.first_layer_mm
        return t


@dataclass
class Borders:
    """Pairs of palette colours that touch in the picture without a visible edge, as in a shaded face."""

    pairs: np.ndarray  # two palette colours in each row
    share: np.ndarray  # of all such borders
    chroma: np.ndarray  # how much a difference in a and b counts, which is less between vivid colours
    difference: np.ndarray  # in the picture

    def false_edges(self, lab: np.ndarray) -> np.ndarray:
        """The cost of edges that appear when the palette colours (second to last axis) are printed as `lab`."""
        d = (lab[..., self.pairs[:, 0], :] - lab[..., self.pairs[:, 1], :]) ** 2
        printed = np.sqrt(d[..., 0] + self.chroma ** 2 * (d[..., 1] + d[..., 2]))
        return EDGE_COST * ((printed - self.difference).clip(0, MOST_EDGE) ** 2 @ self.share)


@dataclass
class Palette:
    lab: np.ndarray
    area: np.ndarray  # share of the picture nearest to each colour
    weight: np.ndarray  # what an error in each colour counts
    borders: Borders | None = None

    @cached_property
    def lookup(self) -> tuple[np.ndarray, np.ndarray]:
        """Evenly spaced sRGB colours in Lab, and the error of each palette colour (column) for them."""
        steps = np.linspace(0, 1, CUBE)
        cube = rgb2lab(np.stack(np.meshgrid(steps, steps, steps, indexing="ij"), -1).reshape(-1, 3)).astype(np.float32)
        return cube, np.stack([deltaE_ciede2000(np.broadcast_to(c, cube.shape), cube)
                               for c in self.lab.astype(np.float32)], axis=1)


def picture_palette(lab: np.ndarray, n_colors: int, drawn: np.ndarray | None = None) -> Palette:
    """The colours of a picture, including those of small areas.

    Area alone would let a plan drop a colour such as the green of an animal's
    eyes. So most of the weight is shared between distinct colours, whatever
    their area. They come from places where neighbouring cells are alike,
    because blends along an edge are not colours of their own. Cells of `drawn`
    lines count too if their colour does not lie between two others.
    """
    picture = lab = lab.astype(np.float32)
    near = np.ones((3, 3), np.uint8)
    even = (cv2.dilate(lab, near) - cv2.erode(lab, near)).max(axis=2).ravel() < 12
    lab = lab.reshape(-1, 3)
    # Group the cells into cubes with sides of 4 in Lab.
    cube = ((lab + [0, 128, 128]) // 4).astype(np.int64) @ [4096, 64, 1]
    count = np.bincount(cube)
    found = np.flatnonzero(count)
    count = count[found]
    means = np.stack([np.bincount(cube, c)[found] for c in lab.T], axis=1) / count[:, None]
    evenly = np.bincount(cube[even], minlength=found[-1] + 1)[found]
    areas = evenly >= max(4, min(50, 2e-4 * len(lab)))
    if not areas.any():
        areas[:] = True
    # Even in a large picture, the smallest parts and lines count if nothing else has a colour like theirs.
    lines = np.bincount(cube[drawn.ravel()], minlength=found[-1] + 1)[found] if drawn is not None else evenly * 0
    small = np.flatnonzero(~areas & ((evenly >= 4) | (lines >= 16)))
    small = small[((means[small, None] - means[areas]) ** 2).sum(axis=2).min(axis=1) > 20 ** 2]
    areas[[i for i in small if evenly[i] >= 4 or not _between(means[i], means[areas])]] = True
    k = min(n_colors, int(areas.sum()))
    cv2.setRNGSeed(0)
    criteria = (cv2.TERM_CRITERIA_EPS + cv2.TERM_CRITERIA_MAX_ITER, 50, 0.1)
    _, group, _ = cv2.kmeans(means[areas].astype(np.float32)[:, None], k, None, criteria, 3, cv2.KMEANS_PP_CENTERS)
    group = group.ravel()
    size = np.bincount(group, count[areas], minlength=k)
    colours = np.stack([np.bincount(group, count[areas] * c, minlength=k) for c in means[areas].T], axis=1) / size[:, None]
    nearest = ((means[:, None] - colours) ** 2).sum(axis=2).argmin(axis=1)
    area = np.bincount(nearest, count, minlength=k) / len(lab)
    apart = deltaE_ciede2000(*np.broadcast_arrays(colours[:, None], colours[None]))
    distinct = 1 / np.exp(-(apart / 14) ** 2).sum(axis=1)
    colour_of = np.zeros(found[-1] + 1, dtype=np.intp)
    colour_of[found] = nearest
    borders = _borders(picture, colour_of[cube].reshape(picture.shape[:2]), colours)
    return Palette(colours, area, 0.3 * area + 0.7 * distinct / distinct.sum(), borders)


def _between(colour: np.ndarray, others: np.ndarray) -> bool:
    """Whether a colour could be a blend of two others."""
    a, b = others[:, None], others[None]
    along = ((colour - a) * (b - a)).sum(axis=2) / np.maximum(((b - a) ** 2).sum(axis=2), 1e-9)
    nearest = a + along.clip(0, 1)[..., None] * (b - a)
    return bool((((colour - nearest) ** 2).sum(axis=2) <= 20 ** 2).any())


def _borders(picture: np.ndarray, colour: np.ndarray, palette: np.ndarray) -> Borders | None:
    """Count where neighbouring cells look alike but belong to different palette colours."""
    k = len(palette)
    count = np.zeros(k * k)
    for a, b in ((np.s_[1:], np.s_[:-1]), (np.s_[:, 1:], np.s_[:, :-1])):
        alike = (((picture[a] - picture[b]) ** 2).sum(axis=2) < 8 ** 2) & (colour[a] != colour[b])
        low, high = np.minimum(colour[a], colour[b])[alike], np.maximum(colour[a], colour[b])[alike]
        count += np.bincount(low * k + high, minlength=k * k)
    found = np.flatnonzero(count)
    if not len(found):
        return None
    pairs = np.stack(np.divmod(found, k), axis=1)
    chroma = 1 / (1 + 0.045 * np.hypot(*palette[pairs].mean(axis=1)[:, 1:].T))
    d = (palette[pairs[:, 0]] - palette[pairs[:, 1]]) ** 2
    difference = np.sqrt(d[:, 0] + chroma ** 2 * (d[:, 1] + d[:, 2]))
    return Borders(pairs, (count[found] / count.sum()).astype(np.float32), chroma.astype(np.float32),
                   difference.astype(np.float32))


@dataclass(frozen=True)
class Plan:
    """Ordered runs bottom-up: (spool index, layer count); counts sum to max_layers."""

    runs: tuple[tuple[int, int], ...]

    def layer_spools(self) -> np.ndarray:
        return np.concatenate([np.full(n, s) for s, n in self.runs])

    def spools(self) -> tuple[int, ...]:
        return tuple(s for s, _ in self.runs)


def group(layer_spools: np.ndarray) -> Plan:
    return Plan(tuple((int(s), len(list(run))) for s, run in itertools.groupby(layer_spools)))


def to_linear(srgb: np.ndarray) -> np.ndarray:
    return np.where(srgb > 0.04045, ((srgb + 0.055) / 1.055) ** 2.4, srgb / 12.92)


def to_srgb(linear: np.ndarray) -> np.ndarray:
    return np.where(linear > 0.0031308, 1.055 * linear ** (1 / 2.4) - 0.055, 12.92 * linear)


class StackModel:
    """Layers are blended when every spool has a solid colour and absorption."""

    # Linear RGB below the first layer: the plain white of the calibration
    # plates, which is also the solid colour of the measured white filament.
    base = (0.843, 0.875, 0.861)

    def __init__(self, library: Sequence[Spool]):
        self.blend = all(f.solid and f.absorption for f in library)
        if self.blend:
            self.solid = np.array([f.solid for f in library])
            self.rate = np.array([f.absorption for f in library])
            return
        rgb = np.array([list(bytes.fromhex(f.hex_color[1:])) for f in library]) / 255.0
        self.absorb = 1.0 - rgb
        k = np.where(self.absorb.mean(axis=1) >= 0.85, 23.66, 8.55)
        effective_td = 1.48 * np.array([f.td_mm for f in library]) ** 0.22
        self.rate = 13.46 / effective_td[:, None] + k[:, None] * self.absorb

    def bare(self, shape: tuple[int, ...]) -> np.ndarray:
        """The state of stacks without any layer."""
        if self.blend:
            return np.broadcast_to(np.array(self.base), (*shape, 3))
        return np.broadcast_to([[1.0], [0.0]], (*shape, 2, 3))

    def add(self, state: np.ndarray, spools: np.ndarray, thickness: float) -> np.ndarray:
        """Put one layer on each stack."""
        transmission = np.exp(-self.rate[spools] * thickness)
        if self.blend:
            return (1.0 - transmission) * self.solid[spools] + transmission * state
        remaining, loss = state[..., 0, :], state[..., 1, :]
        return np.stack([remaining * transmission, loss * transmission + self.absorb[spools] * (1.0 - transmission)], -2)

    def colours(self, state: np.ndarray) -> np.ndarray:
        """What each stack looks like from above (sRGB)."""
        return to_srgb(state) if self.blend else 1.0 - (1.0 - state[..., 0, :]) * state[..., 1, :]

    def tables(self, layer_spools: np.ndarray, thickness: np.ndarray) -> np.ndarray:
        """Add each new layer above the previous stack, keeping every possible height (sRGB)."""
        table = np.ones((*layer_spools.shape, 3))
        state = self.bare(layer_spools.shape[:1])
        for i, spools in enumerate(layer_spools.T):
            state = self.add(state, spools, thickness[i])
            table[:, i] = self.colours(state)
        return table


@dataclass(frozen=True)
class Candidate:
    plan: Plan
    score: float
    error: float  # expected mean dE2000 over the picture


class Scorer:
    """Score plans for one picture. Lower is better."""

    def __init__(self, palette: Palette, library: Sequence[Spool], settings: PlanSettings,
                 required: Iterable[int] = (), locked: np.ndarray | None = None):
        """`locked` has the filament of each layer that must stay as it is, and -1 for the others."""
        self.model, self.locked = StackModel(library), locked
        self.library, self.settings, self.required = library, settings, frozenset(required)
        self.area, self.weight = palette.area.astype(np.float32), palette.weight.astype(np.float32)
        lab = rgb2lab(np.array([list(bytes.fromhex(f.hex_color[1:])) for f in library]) / 255.0)
        self.alike = deltaE_ciede2000(*np.broadcast_arrays(lab[:, None], lab[None])) < 6
        self.borders = palette.borders
        self.cube, self.lookup = palette.lookup

    def place(self, srgb: np.ndarray) -> np.ndarray:
        """Where to look up each colour."""
        r, g, b = np.moveaxis(np.rint(srgb.clip(0, 1) * (CUBE - 1)).astype(np.intp), -1, 0)
        return (r * CUBE + g) * CUBE + b

    def errors(self, srgb: np.ndarray) -> np.ndarray:
        """The error of each palette colour (last axis) for each given colour."""
        return self.lookup[self.place(srgb)]

    def mismatch(self, errors: np.ndarray) -> np.ndarray:
        """Combine palette errors so that one large error counts more than several small ones."""
        return errors @ self.weight + 0.5 * np.sqrt(errors ** 2 @ self.weight)

    def rate(self, plans: Sequence[Plan]) -> list[Candidate]:
        thickness = self.settings.thickness()
        rated = []
        for start in range(0, len(plans), 256):
            batch = plans[start:start + 256]
            layers = np.stack([p.layer_spools() for p in batch])
            place = self.place(self.model.tables(layers, thickness))
            errors = self.lookup[place]
            nearest = errors.argmin(axis=1)
            best = np.take_along_axis(errors, nearest[:, None], axis=1)[:, 0]
            score = self.mismatch(best) + [CHANGE_COST * (len(p.runs) - 1) + FILAMENT_COST * len(set(p.spools()))
                                           for p in batch]
            if self.borders:
                score += self.borders.false_edges(self.cube[np.take_along_axis(place, nearest, axis=1)])
            if self.required:
                # A filament above the highest layer any colour needs is not printed.
                top = nearest.max(axis=1)
                score[[not self.required <= set(row[:t + 1]) for row, t in zip(layers, top)]] = np.inf
            rated += map(Candidate, batch, score.tolist(), (best @ self.area).tolist())
        return rated

    def allowed(self, plan: Plan) -> Plan | None:
        """The plan with the locked layers in their place, unless it then exceeds the limits."""
        if self.locked is not None:
            plan = group(np.where(self.locked < 0, plan.layer_spools(), self.locked))
        fits = len(plan.runs) <= self.settings.max_swaps + 1 and len(set(plan.spools())) <= self.settings.max_colors
        return plan if fits else None

    def different(self, candidates: Iterable[Candidate], others: Sequence[Candidate]) -> Iterator[Candidate]:
        """The candidates that differ from all the others in the colours they use or by at least three changes."""
        for c in candidates:
            for other in others:
                same = self.alike[np.ix_(list(set(c.plan.spools())), list(set(other.plan.spools())))]
                if same.any(axis=0).all() and same.any(axis=1).all() and abs(len(c.plan.runs) - len(other.plan.runs)) < 3:
                    break
            else:
                yield c


def build_stacks(scorer: Scorer, width: int, variants: int) -> list[Candidate]:
    """Add one filament at a time to the most promising stacks, from the bottom up.

    `variants` is how many thicknesses to keep of stacks with the same filaments
    and the same one on top.
    """
    model, settings = scorer.model, scorer.settings
    n, most = len(scorer.library), settings.max_layers
    spools = np.arange(n)
    required = np.isin(spools, list(scorer.required))
    sizes = np.unique(np.geomspace(1, max(1, most // 2), 12).astype(int))
    # The bottom filament fills whatever height the others leave, so start from a thick one.
    state = model.add(model.bare((n,)), spools, settings.layer_mm * max(1, most // 2))
    errors = scorer.errors(model.colours(state))
    # Starting from the best ones keeps the memory for a long list of filaments small.
    start = np.sort(np.argsort(np.where(required, -1, scorer.mismatch(errors)))[:max(width, 128, len(scorer.required))])
    state, errors = state[start], errors[start]
    runs = [((int(s), 0),) for s in start]
    used, has = np.zeros(len(start), dtype=int), np.eye(n, dtype=bool)[start]
    found = {}
    best, since = np.inf, 0
    for changes in range(settings.max_swaps + 1):
        cost = scorer.mismatch(errors) + FILAMENT_COST * has.sum(axis=1) + CHANGE_COST * changes
        complete = (has | ~required).all(axis=1)
        for i in np.flatnonzero(complete):
            found[Plan(((runs[i][0][0], most - int(used[i])), *runs[i][1:]))] = cost[i]
        lowest = cost[complete].min(initial=np.inf)
        since = 0 if lowest < best - 1e-6 else since + 1
        best = min(best, lowest)
        # Without a limit, stop once further changes no longer help.
        if changes == settings.max_swaps or best < np.inf and since > 3:
            break
        shape = len(runs), n
        below = state[:, None]
        reached = np.broadcast_to(errors[:, None], (*shape, errors.shape[1]))
        rows, states, reaches = [], [], []
        for size in range(1, sizes[-1] + 1):
            below = model.add(below, spools, settings.layer_mm)
            reached = np.minimum(reached, scorer.errors(model.colours(below)))
            if size in sizes:
                value = scorer.mismatch(reached) + 0.1 * settings.layer_mm * size
                value[used + size >= most] = np.inf
                rows.append(value)
                states.append(below)
                reaches.append(reached)
        value = np.stack(rows, axis=2)
        # Count what each row would have with each filament added.
        held, wanted = (rows.sum(axis=1, keepdims=True) + ~rows for rows in (has, has | required))
        missing = wanted - held
        value += (FILAMENT_COST * held + missing)[..., None]  # a push towards the required ones
        value[(wanted > settings.max_colors) | (missing > settings.max_swaps - changes - 1)] = np.inf
        value[np.arange(len(runs)), [r[-1][0] for r in runs]] = np.inf
        kept, alike = [], {}
        for flat in np.argsort(value, axis=None)[:width * 12]:
            i, s, k = map(int, np.unravel_index(flat, value.shape))
            if not np.isfinite(value[i, s, k]):
                break
            kind = (has[i] | (spools == s)).tobytes(), s
            if alike.get(kind, 0) < variants:
                alike[kind] = alike.get(kind, 0) + 1
                kept.append((i, s, k))
                if len(kept) == width:
                    break
        if not kept:
            break
        state = np.stack([states[k][i, s] for i, s, k in kept])
        errors = np.stack([reaches[k][i, s] for i, s, k in kept])
        used = np.array([used[i] + sizes[k] for i, _, k in kept])
        has = np.stack([has[i] | (spools == s) for i, s, _ in kept])
        runs = [(*runs[i], (s, int(sizes[k]))) for i, s, k in kept]
    plans = sorted(found, key=found.get)
    if scorer.locked is not None:
        # Fill every gap with one filament, or with the one below it, which adds the fewest changes.
        below = np.maximum.accumulate(np.where(scorer.locked < 0, -1, np.arange(most)))
        plans += [Plan(((int(s), most),)) for s in spools]
        plans.append(group(scorer.locked[np.where(below < 0, np.argmax(scorer.locked >= 0), below)]))
        plans = list(dict.fromkeys(filter(None, map(scorer.allowed, plans))))
    return scorer.rate(plans)


def _variations(plan: Plan, scorer: Scorer) -> list[Plan]:
    """Plans one step away: another thickness, filament or order, or one run more or less."""
    runs, n_spools, settings = list(plan.runs), len(scorer.library), scorer.settings
    found = {}

    def offer(changed: list[tuple[int, int]]) -> None:
        merged: list[tuple[int, int]] = []
        for s, n in changed:
            if n and merged and merged[-1][0] == s:
                merged[-1] = s, merged[-1][1] + n
            elif n:
                merged.append((s, n))
        # The bottom run takes up the difference in height.
        merged[0] = merged[0][0], merged[0][1] + settings.max_layers - sum(n for _, n in merged)
        if merged[0][1] > 0 and (allowed := scorer.allowed(Plan(tuple(merged)))):
            found[allowed] = None

    for i, (spool, n) in enumerate(runs):
        below, above = runs[:i], runs[i + 1:]
        for s in range(n_spools):
            offer([*below, (s, n), *above])
            offer([(s if other == spool else other, m) for other, m in runs])
            for thick in (1, 2, 4, 10):
                offer([*below, (spool, n), (s, thick), *above])
        for step in (-8, -4, -2, -1, 1, 2, 4, 8) if i else ():
            if n + step >= 0:
                offer([*below, (spool, n + step), *above])
                if runs[i - 1][1] >= step and i > 1:
                    offer([*below[:-1], (runs[i - 1][0], runs[i - 1][1] - step), (spool, n + step), *above])
        if i and above:
            offer([*below, above[0], (spool, n), *above[1:]])
    found.pop(plan, None)
    return list(found)


def improve(candidate: Candidate, scorer: Scorer, avoid: Sequence[Candidate] = ()) -> Candidate:
    """Take the best step until none helps, without becoming like the plans to avoid."""
    while True:
        options = scorer.rate(_variations(candidate.plan, scorer))
        better = sorted((c for c in options if c.score < candidate.score - 1e-3), key=lambda c: c.score)
        step = next(scorer.different(better, avoid), None)
        if step is None:
            return candidate
        candidate = step


def pick_plans(scorer: Scorer, count: int = 1, width: int = 128, variants: int = 4, starts: int = 20,
               known: Iterable[Plan] = ()) -> list[Candidate]:
    """Up to `count` clearly different plans, best first. The search also tries to improve the `known` ones."""
    settings, required = scorer.settings, scorer.required
    if len(required) > min(settings.max_colors, settings.max_swaps + 1, settings.max_layers):
        raise ValueError(f"{len(required)} required filaments do not fit within {settings.max_colors} filaments, "
                         f"{settings.max_swaps} changes and {settings.max_layers} layers")
    stacks = sorted((c for c in build_stacks(scorer, width, variants) if c.score < np.inf), key=lambda c: c.score)
    # Stacks that are alike mostly end up as the same plan.
    begin = [c for c in scorer.rate(list(filter(None, map(scorer.allowed, known)))) if c.score < np.inf]
    while len(begin) < max(starts, 2 * count) and (stack := next(scorer.different(stacks, begin), None)):
        begin.append(stack)
    improved = sorted((improve(c, scorer) for c in begin), key=lambda c: c.score)
    chosen = improved[:1]
    while len(chosen) < count:
        again = list(itertools.islice(scorer.different([*improved, *begin], chosen), 5))
        if not again:
            break
        chosen.append(min((improve(c, scorer, chosen) for c in again), key=lambda c: c.score))
    return sorted(chosen, key=lambda c: c.score)


def join_layers(error: np.ndarray, layer_spools: np.ndarray, thickness: np.ndarray,
                highest_mm: float, required: Iterable[int] = ()) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Join thin layers of one filament where the picture does not need the steps between them.

    `error` is the error of each picture colour (row) at the top of each layer
    (column), and is used as working space. Returns the layers whose tops remain,
    the height of each, and the remaining layer that suits each colour best. The
    result is as if the layers between two remaining tops were printed as one.
    The first layer never changes, and layers no colour needs at the top go,
    except the last one of a required filament.
    """
    allowed = error.min(axis=1) + JOIN_LOSS
    heights = thickness.astype(float)
    kept = list(range(error.shape[1]))
    nearest = np.zeros((len(error), 2), dtype=np.intp)
    changed = np.ones(len(error), dtype=bool)
    while len(kept) > 1:
        rows = np.flatnonzero(changed)
        for i in range(0, len(rows), 65536):  # in parts, because a large photograph has millions of colours
            part = rows[i:i+65536]
            nearest[part] = np.argpartition(error[part], (0, 1), axis=1)[:, :2]
        # How far each colour stays below its limit if its best layer top goes.
        left = np.full(error.shape[1], JOIN_LOSS)
        np.minimum.at(left, nearest[:, 0], allowed - error[np.arange(len(error)), nearest[:, 1]])
        top = kept[-1]
        fixed = layer_spools[top] in required and layer_spools[top] not in layer_spools[kept[:-1]]
        gone = max((i for i, above in zip(kept[1:], [*kept[2:], None]) if above is None and not fixed or above and (
                    layer_spools[i] == layer_spools[above] and heights[i] + heights[above] <= highest_mm + 1e-9)),
                   key=left.__getitem__, default=None)
        if gone is None or left[gone] < 0:
            break
        if gone != kept[-1]:
            heights[kept[kept.index(gone) + 1]] += heights[gone]
        kept.remove(gone)
        error[:, gone] = np.inf
        changed = (nearest == gone).any(axis=1)
    return np.array(kept), heights[kept].round(6), np.searchsorted(kept, error.argmin(axis=1))
