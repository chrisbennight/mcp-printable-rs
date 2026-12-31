"""Closed mesh of a rectangular stack. Rows run from front to back on the bed."""

import numpy as np


def _edges(count: int, length: float) -> np.ndarray:
    # A 0.002 mm transition keeps walls effectively upright while avoiding
    # coincident points where four different pixel heights meet.
    interior = np.arange(1, count) * length / count
    return np.r_[0, (interior[:, None] + [-0.001, 0.001]).ravel(), length]


def square_steps(heights: np.ndarray, size_mm: tuple[float, float]):
    """Join strips of equal height, retaining both sides of every step."""
    rows, cols = heights.shape
    x, y = _edges(cols, size_mm[0]), _edges(rows, size_mm[1])
    levels = heights[::-1].repeat(2, 0).repeat(2, 1)
    # Consecutive identical rows form one flat strip, including its ends.
    boundary = np.any(levels[:-1] != levels[1:], axis=1)
    keep_row = np.r_[True, boundary] | np.r_[boundary, True]
    y, levels = y[keep_row], levels[keep_row]
    changes = np.diff(levels, axis=1) != 0
    # Each row includes the ends of steps in its immediate neighbours.
    # Otherwise a long triangle can cut diagonally across a step.
    needed = changes.copy()
    needed[:-1] |= changes[1:]
    needed[1:] |= changes[:-1]
    keep = np.pad(needed, ((0, 0), (1, 0)), constant_values=True)
    keep[:, :-1] |= needed
    keep[:, -1] = True
    row, col = np.nonzero(keep)
    vertices = np.column_stack((x[col], y[row], levels[row, col]))
    first = np.searchsorted(row, np.arange(len(y)))
    last = np.r_[first[1:], len(row)] - 1

    # Advance whichever edge ends first. At a tie advance the front edge
    # first, then the back. Both strips reuse the same vertices on their seam.
    triangles = []
    for lo, mid, hi in zip(first, first[1:], last[1:]):
        front, back = np.arange(lo, mid - 1), np.arange(mid, hi)
        across = np.searchsorted(col[mid:hi], col[front + 1]) + mid - 1
        triangles.append(np.column_stack((front, front + 1, across)))
        across = np.searchsorted(col[lo:mid], col[back + 1], side="right") + lo - 1
        triangles.append(np.column_stack((back + 1, back, across)))

    # Walk the top perimeter counterclockwise, then close the sides and bottom.
    rim = np.r_[np.arange(first[0], last[0]), last[:-1],
                np.arange(last[-1], first[-1], -1), first[:0:-1]]
    base = np.arange(len(rim)) + len(vertices)
    next_rim, next_base = np.roll(rim, -1), np.roll(base, -1)
    triangles.extend((np.column_stack((rim, base, next_base)),
                      np.column_stack((rim, next_base, next_rim)),
                      np.column_stack((next_base, base, np.full(len(base), base[-1] + 1)))))
    bottom = np.column_stack((vertices[rim, :2], np.zeros(len(rim))))
    centre = [size_mm[0] / 2, size_mm[1] / 2, 0]
    return np.vstack((vertices, bottom, centre)), np.vstack(triangles)
