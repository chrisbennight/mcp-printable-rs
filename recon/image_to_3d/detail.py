"""Make every raised part of a height map wide and long enough to print.

Two cells are one line of filament wide. The slicer drops a raised part, or a
piece of one, that is narrower than a line, and leaves only a faint dot of one
that is a line wide but shorter than two lines. A recess of any width prints,
because it is only the space between raised parts. In a drawing, cells beside a
small raised part are raised until it prints, on the side where this does not
fill a narrow recess. Where both are too dense to print, the one that differs
more from its surroundings stays. In a photograph such a part is mostly noise:
what is narrower than a line is lowered, and a faint dot stays.
"""

import itertools

import cv2
import numpy as np

LINE = 2  # cells
LENGTH = 2 * LINE
# The four squares of 2 x 2 cells that contain a cell, as cells relative to it.
SQUARES = np.array([(0, 0), (0, -1), (-1, 0), (-1, -1)])[:, None] + [(0, 0), (0, 1), (1, 0), (1, 1)]


def _windows(h, inner, outer, edge):
    """`outer` over the four squares containing each cell of `inner` over each square."""
    h = np.pad(h, 1, constant_values=edge)
    square = inner(inner(h[:-1, :-1], h[:-1, 1:]), inner(h[1:, :-1], h[1:, 1:]))
    return outer(outer(square[:-1, :-1], square[:-1, 1:]), outer(square[1:, :-1], square[1:, 1:]))


def _opened(h):
    """Each cell at the height where it is part of a raised part one line wide."""
    return _windows(h, np.minimum, np.maximum, np.iinfo(h.dtype).min)


def _closed(h):
    """Each cell at the height where it is part of a recess one line wide."""
    return _windows(h, np.maximum, np.minimum, np.iinfo(h.dtype).min)


def _stands_out(h):
    """How far each cell is from the average height around it."""
    size = 6 * LINE + 1
    return np.abs(h - cv2.blur(h.astype(np.float32), (size, size)))


def _widen(h, stands_out, drawn):
    """Widen every narrow raised part to one line, unless that fills a narrow recess that stands out more."""
    rows, cols = h.shape
    for turn in range(2 * len(SQUARES)):
        # Widen towards one corner at a time, so that parts on either side of
        # a recess do not both grow into it.
        opened = _opened(h)
        y, x = np.nonzero(h > opened)
        if not len(y):
            break
        need, loses = h[y, x], (h[y, x] - opened[y, x]) * stands_out[y, x]
        narrow = np.where(_closed(h) > h, stands_out, 0)
        cy, cx = (v[:, None, None] + SQUARES[..., axis] for axis, v in enumerate((y, x)))
        inside = ((cy >= 0) & (cy < rows) & (cx >= 0) & (cx < cols)).all(-1)
        cy, cx = cy.clip(0, rows - 1), cx.clip(0, cols - 1)
        rise = np.maximum(need[:, None, None] - h[cy, cx].astype(np.int32), 0)
        # Spare narrow recesses first, then change as little as possible.
        cost = (narrow[cy, cx] * (rise > 0)).max(-1) * 1024 + rise.sum(-1)
        best = np.where(inside, cost, np.inf).argmin(1)
        row = np.arange(len(y))
        # The part always widens into a recess at least a line wide. In a narrower
        # one, lowering the part loses less if the cells to fill stand out more.
        filled = (rise * narrow[cy, cx]).sum(-1)[row, best]
        now = drawn[y, x] & inside[row, best] & (filled <= loses) & (best == turn % len(SQUARES))
        h = h.copy()
        np.maximum.at(h, (cy[now, best[now]], cx[now, best[now]]), need[now, None])
    return _opened(h)


def _join_corners(h, drawn):
    """Widen narrow raised parts and leave no two parts of a layer that touch only at a corner."""
    stands_out = _stands_out(h)
    for turn in itertools.count():
        raising = turn < 3  # lowering alone always ends
        h = _widen(h, stands_out, drawn) if raising else _opened(h)
        found = False
        for flip in (1, -1):  # both diagonals
            g, out = h[:, ::flip], stands_out[:, ::flip]
            a, b, c, d = g[:-1, :-1], g[:-1, 1:], g[1:, :-1], g[1:, 1:]
            y, x = np.nonzero(np.minimum(a, d) > np.maximum(b, c))
            if not len(y):
                continue
            found = True
            g = g.copy()
            high, low = np.minimum(a, d)[y, x], np.maximum(b, c)[y, x]
            # Fill both low cells, which makes a square that prints, unless they
            # belong to a narrow recess that stands out more: then lower one of
            # the raised ones.
            closed = _closed(g) > g
            narrow = closed[y, x + 1] | closed[y + 1, x]
            fill = ~narrow | (np.maximum(out[y, x + 1], out[y + 1, x]) <= np.minimum(out[y, x], out[y + 1, x + 1]))
            fill &= raising
            np.maximum.at(g, (y[fill], x[fill] + 1), high[fill])
            np.maximum.at(g, (y[fill] + 1, x[fill]), high[fill])
            lower = (a[y, x] > d[y, x]).astype(int)
            np.minimum.at(g, ((y + lower)[~fill], (x + lower)[~fill]), low[~fill])
            h = g[:, ::flip]
        if not found:
            return h


def _parts(h, level):
    """The separate parts of a layer, and which of them are too small to print."""
    _, label, box, _ = cv2.connectedComponentsWithStats((h >= level).astype(np.uint8), connectivity=4)
    sides = box[:, [cv2.CC_STAT_WIDTH, cv2.CC_STAT_HEIGHT]]
    small = (sides.min(1) <= LINE) & (sides.max(1) < LENGTH)
    small[0] = False  # the cells below this layer
    return label, small


def _lengthen(h, drawn, extend=True):
    """Extend every drawn piece that is too small to print, or level it where that loses less.

    An extension is one line wide. It stops at a neighbouring part, which
    makes it a bridge, or as soon as the piece is long enough to print alone.
    """
    h = h.copy()
    rows, cols = h.shape
    stands_out = _stands_out(h)
    ahead, across = np.mgrid[LINE:LENGTH, 0:LINE]
    directions = np.array([(ahead, across), (1 - ahead, across), (across, ahead), (across, 1 - ahead)])
    bridged = lengthened = 0
    for level in range(int(h.max()), int(h.min()), -1):
        while True:
            label, small = _parts(h, level)
            small &= np.bincount(label[drawn], minlength=len(small)) > 0
            y, x = np.nonzero(small[label])
            if not len(y):
                break
            # The first cell of a piece in reading order is a corner of a square that prints.
            piece, first, of = np.unique(label[y, x], return_index=True, return_inverse=True)
            cy, cx = (v[first][:, None, None, None] + directions[:, axis] for axis, v in enumerate((y, x)))
            inside = (cy >= 0) & (cy < rows) & (cx >= 0) & (cx < cols)
            cy, cx = cy.clip(0, rows - 1), cx.clip(0, cols - 1)
            other = inside & (label[cy, cx] != 0) & (label[cy, cx] != piece[:, None, None, None])
            joined = np.logical_or.accumulate(other.any(-1), -1)
            added = ~joined
            rise = added[..., None] * np.maximum(level - h[cy, cx].astype(np.int32), 0)
            cost = (rise * stands_out[cy, cx]).sum((-1, -2))
            cost[(added & ~inside.all(-1)).any(-1)] = np.inf
            best = np.arange(len(piece)), cost.argmin(1)
            # As in `_widen`, level a piece where extending it loses more, such
            # as a tiny hole in a letter whose extension would cut the letter.
            longer = extend & (cost[best] <= np.bincount(of, stands_out[y, x]))
            level_out = ~longer[of]
            h[y[level_out], x[level_out]] = level - 1
            # The new end may also touch a part that lies just beyond it.
            ends = np.pad(label, 1)[cy[best][..., None] + [0, 2, 1, 1], cx[best][..., None] + [1, 1, 0, 2]]
            touches = (ends != 0) & (ends != piece[:, None, None, None]) & added[best][..., None, None]
            bridges = joined[best].any(-1) | touches.any((1, 2, 3))
            bridged += int((longer & bridges).sum())
            lengthened += int((longer & ~bridges).sum())
            cells = (added[best] & longer[:, None])[..., None] & inside[best]
            cells = cy[best][cells], cx[best][cells]
            h[cells] = np.maximum(h[cells], level)
    return h, bridged, lengthened


def printable(h: np.ndarray, drawn: np.ndarray) -> tuple[np.ndarray, dict]:
    """The height map the printer can produce, closest to `h`, and how it differs.

    `drawn` marks cells on the edges of lettering and line art, whose smallest
    pieces matter. Elsewhere a piece too small to print is photographic noise.
    """
    wanted = h.astype(np.int16)
    h, bridged, lengthened = _lengthen(_join_corners(wanted, drawn), drawn)
    h = _join_corners(h, drawn)
    # Joining corners can cut off a piece. Level what is still too small.
    h, _, _ = _lengthen(h, drawn, extend=False)
    return h, {"changed": h != wanted, "bridged": bridged, "lengthened": lengthened}
