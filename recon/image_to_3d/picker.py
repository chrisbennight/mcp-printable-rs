"""Rank sequences using mean plus half the 95th percentile colour error.

The ranking follows Kromacut (vycdev/Kromacut, src/lib/autoPaint.ts).
StackModel predicts the colours. With a solid colour and absorption for each
filament it blends every layer over the ones below. With only transmission
distances it uses Garnet Liu's stacked-filament model, doi:10.31224/7794,
equations 1 to 7. Shared coefficients of that model were fitted on photos of
22 MakerWorld prints with the paper's black coefficient.
"""

from __future__ import annotations

import itertools
import math
from dataclasses import dataclass
from typing import Sequence

import cv2
import numpy as np
from skimage.color import deltaE_ciede2000, rgb2lab


# CIEDE2000. Joining layers may cost any colour of the picture at most this much; about 2 is just noticeable.
JOIN_LOSS = 1.0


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
    swap_penalty: float = 0.1

    @property
    def max_layers(self) -> int:
        return 1 + int((self.max_height_mm - self.first_layer_mm) / self.layer_mm + 1e-6)

    def thickness(self) -> np.ndarray:
        t = np.full(self.max_layers, self.layer_mm)
        t[0] = self.first_layer_mm
        return t


@dataclass
class Palette:
    lab: np.ndarray
    weight: np.ndarray


def lab_palette(lab: np.ndarray, n_colors: int) -> Palette:
    pixels = lab.reshape(-1, 3).astype(np.float32)
    k = min(n_colors, len(np.unique(pixels.round(1), axis=0)))
    cv2.setRNGSeed(0)
    criteria = (cv2.TERM_CRITERIA_EPS + cv2.TERM_CRITERIA_MAX_ITER, 50, 0.1)
    _, labels, centres = cv2.kmeans(pixels, k, None, criteria, 3, cv2.KMEANS_PP_CENTERS)
    return Palette(centres.astype(np.float64), np.bincount(labels.ravel(), minlength=k) / len(labels))


@dataclass(frozen=True)
class Plan:
    """Ordered runs bottom-up: (spool index, layer count); counts sum to max_layers."""

    runs: tuple[tuple[int, int], ...]

    def layer_spools(self) -> np.ndarray:
        return np.concatenate([np.full(n, s) for s, n in self.runs])

    def spools(self) -> tuple[int, ...]:
        return tuple(s for s, _ in self.runs)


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

    def tables(self, layer_spools: np.ndarray, thickness: np.ndarray) -> np.ndarray:
        """Add each new layer above the previous stack, keeping every possible height (sRGB)."""
        table = np.ones((*layer_spools.shape, 3))
        if self.blend:
            below = np.array(self.base)
            for i, spools in enumerate(layer_spools.T):
                transmission = np.exp(-self.rate[spools] * thickness[i])
                below = (1.0 - transmission) * self.solid[spools] + transmission * below
                table[:, i] = below
            return to_srgb(table)
        remaining = 1.0
        loss = 0.0
        for i, spools in enumerate(layer_spools.T):
            transmission = np.exp(-self.rate[spools] * thickness[i])
            remaining = remaining * transmission
            loss = loss * transmission + self.absorb[spools] * (1.0 - transmission)
            table[:, i] = 1.0 - (1.0 - remaining) * loss
        return table


def weighted_percentile(values: np.ndarray, weight: np.ndarray, q: float) -> np.ndarray:
    """Per row of `values` (B, P): smallest value whose cumulative weight reaches q."""
    order = np.argsort(values, axis=1)
    v = np.take_along_axis(values, order, axis=1)
    cw = np.cumsum(weight[order], axis=1)
    idx = np.argmax(cw >= q * cw[:, -1:] - 1e-12, axis=1)
    return v[np.arange(len(v)), idx]


def plan_scores(plans: Sequence[Plan], palette: Palette, model: StackModel, settings: PlanSettings,
                chunk: int = 128) -> np.ndarray:
    thickness = settings.thickness()
    out = np.empty(len(plans))
    for start in range(0, len(plans), chunk):
        batch = plans[start:start + chunk]
        layers = np.stack([p.layer_spools() for p in batch])
        tables = rgb2lab(model.tables(layers, thickness))
        a, b = np.broadcast_arrays(palette.lab[None, :, None, :], tables[:, None, :, :])
        err = deltaE_ciede2000(a, b).min(axis=2)
        score = err @ palette.weight + 0.5 * weighted_percentile(err, palette.weight, 0.95)
        swaps = np.array([len(p.runs) - 1 for p in batch])
        out[start:start + len(batch)] = score + settings.swap_penalty * swaps
    return out


def even_split(spools: Sequence[int], n_layers: int) -> Plan:
    r = len(spools)
    counts = [n_layers // r + (1 if i < n_layers % r else 0) for i in range(r)]
    return Plan(tuple(zip(spools, counts)))


def valid_sequence(spools: Sequence[int], settings: PlanSettings) -> bool:
    return (len(spools) <= settings.max_swaps + 1 and len(set(spools)) <= settings.max_colors
            and all(a != b for a, b in zip(spools, spools[1:])) and len(spools) <= settings.max_layers)


def refine_split(plan: Plan, palette: Palette, model: StackModel, settings: PlanSettings,
                 max_rounds: int = 60) -> tuple[Plan, float]:
    """Move layers between runs while that lowers the score (best move first)."""
    best = plan
    best_score = float(plan_scores([plan], palette, model, settings)[0])
    for _ in range(max_rounds):
        counts = [n for _, n in best.runs]
        moves = []
        for i, j in itertools.permutations(range(len(counts)), 2):
            for step in (8, 4, 2, 1):
                if counts[i] - step >= 1:
                    c = counts.copy()
                    c[i] -= step
                    c[j] += step
                    moves.append(Plan(tuple(zip(best.spools(), c))))
        if not moves:
            break
        scores = plan_scores(moves, palette, model, settings)
        k = int(scores.argmin())
        if scores[k] >= best_score - 1e-6:
            break
        best, best_score = moves[k], float(scores[k])
    return best, best_score


def _insertions(plan: Plan, n_spools: int, settings: PlanSettings) -> list[Plan]:
    """Plans with one more run, taking layers from the run it is inserted into or next to."""
    seq = list(plan.spools())
    counts = [n for _, n in plan.runs]
    allowed = range(n_spools) if len(set(seq)) < settings.max_colors else sorted(set(seq))
    out = []
    for pos in range(len(seq) + 1):
        for s in allowed:
            new_seq = seq[:pos] + [s] + seq[pos:]
            if not valid_sequence(new_seq, settings):
                continue
            donor = min(pos, len(seq) - 1)
            give = counts[donor] // 2
            if give < 1:
                continue
            c = counts.copy()
            c[donor] -= give
            c.insert(pos, give)
            out.append(Plan(tuple(zip(new_seq, c))))
    return out


@dataclass
class Candidate:
    plan: Plan
    score: float


def pick_plans(palette: Palette, library: Sequence[Spool], settings: PlanSettings,
               top_n: int = 5, refine_top: int = 40,
               exhaustive_limit: int = 1500, beam_width: int = 64, repeat_rounds: int = 3) -> list[Plan]:
    model = StackModel(library)
    n = len(library)
    max_distinct_runs = min(settings.max_colors, settings.max_swaps + 1, settings.max_layers, n)
    total = sum(math.perm(n, r) for r in range(1, max_distinct_runs + 1))
    pool: dict[tuple[int, ...], float] = {}
    exhaustive = total <= exhaustive_limit
    if exhaustive:
        seqs = [s for r in range(1, max_distinct_runs + 1) for s in itertools.permutations(range(n), r)]
        scores = plan_scores([even_split(s, settings.max_layers) for s in seqs], palette, model, settings)
        pool = dict(zip(seqs, scores))
    else:
        frontier = [(s,) for s in range(n)]
        for r in range(1, max_distinct_runs + 1):
            scores = plan_scores([even_split(s, settings.max_layers) for s in frontier], palette, model, settings)
            pool.update(zip(frontier, scores))
            keep = [frontier[i] for i in np.argsort(scores)[:beam_width]]
            frontier = [s + (x,) for s in keep for x in range(n) if x not in s]
    ranked = sorted(pool, key=pool.get)[:refine_top]
    refined: dict[tuple, Candidate] = {}
    for seq in ranked:
        plan, score = refine_split(even_split(seq, settings.max_layers), palette, model, settings)
        refined[plan.runs] = Candidate(plan, score)
    # Repeated filaments and extra runs within the swap limit.
    # Every refined plan may grow: a short plan (white, black) can become the
    # best once a run is repeated (white, black, white) even when it ranked
    # low without the repeat.
    frontier = list(refined.values())
    for _ in range(repeat_rounds):
        grown = []
        for cand in frontier:
            options = _insertions(cand.plan, n, settings)
            if not options:
                continue
            scores = plan_scores(options, palette, model, settings)
            for k in np.argsort(scores)[:3]:
                plan, score = refine_split(options[k], palette, model, settings)
                if score < cand.score - 0.05 and plan.runs not in refined:
                    c = Candidate(plan, score)
                    refined[plan.runs] = c
                    grown.append(c)
        if not grown:
            break
        frontier = sorted(grown, key=lambda c: c.score)[:10]
    best = sorted(refined.values(), key=lambda c: c.score)
    # One entry per distinct spool sequence (keep its best split).
    seen, out = set(), []
    for c in best:
        if c.plan.spools() not in seen:
            seen.add(c.plan.spools())
            out.append(c)
    return [c.plan for c in out[:top_n]]


def join_layers(error: np.ndarray, layer_spools: np.ndarray, thickness: np.ndarray,
                highest_mm: float) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Join thin layers of one filament where the picture does not need the steps between them.

    `error` is the error of each picture colour (row) at the top of each layer
    (column), and is used as working space. Returns the layers whose tops remain,
    the height of each, and the remaining layer that suits each colour best. The
    result is as if the layers between two remaining tops were printed as one.
    The first layer never changes, and layers no colour needs at the top go.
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
        gone = max((i for i, above in zip(kept[1:], [*kept[2:], None]) if above is None or (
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
