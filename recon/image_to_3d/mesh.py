"""Closed mesh of a rectangular stack. Rows run from front to back on the bed."""

import numpy as np


def _runs(changed):
    """Stretches between marked positions along the last axis, as (line, start, end)."""
    line, start = np.nonzero(changed[:, :-1])
    end = np.r_[start[1:], 0]
    end[np.r_[line[1:] != line[:-1], True]] = changed.shape[1] - 1
    return line, start, end


def _fill(low, right, left, high):
    """Triangulate rectangles that have extra points along their sides.

    Each side is (sorted keys, point of each key, first key, last key), and
    the points of a side run away from the corner shared by `low` and `left`.
    """
    def chain(*sides):
        points, faces = [], []
        for second, (keys, index, first, last) in enumerate(sides):
            begin = np.searchsorted(keys, first) + second  # the corner belongs to the first side
            count = np.searchsorted(keys, last) + 1 - begin
            face = np.repeat(np.arange(len(count)), count)
            points.append(index[np.arange(len(face)) + (begin - np.r_[0, np.cumsum(count)[:-1]])[face]])
            faces.append(face)
        face = np.concatenate(faces)
        order = np.argsort(face, kind="stable")
        face = face[order]
        end = np.flatnonzero(np.r_[face[1:] != face[:-1], True])
        return np.concatenate(points)[order], face, np.r_[0, end[:-1] + 1], end

    # Two chains of points join the nearest corner to the farthest. Each edge
    # of one chain meets a point of the other, so no triangle is flat.
    near, near_face, near_start, near_end = chain(low, right)
    far, far_face, far_start, far_end = chain(left, high)
    edge = np.ones(len(near), bool)
    edge[near_start] = edge[near_end] = False
    a = np.flatnonzero(edge)
    edge = np.ones(len(far), bool)
    edge[far_end] = edge[far_end - 1] = False
    b = np.flatnonzero(edge)
    triangles = (np.column_stack((near[a], near[a + 1], far[far_end - 1][near_face[a]])),
                 np.column_stack((far[b + 1], far[b], near[near_start + 1][far_face[b]])))
    return np.concatenate(triangles), np.r_[near_face[a], far_face[b]]


def square_steps(levels: np.ndarray, tops_mm: np.ndarray, size_mm: tuple[float, float]):
    """Flat tops and upright walls, with points only where the outline of a step turns.

    `levels` indexes `tops_mm`, the height of each level. Two parts of a level
    must not meet only at a corner: four walls would share that upright edge.
    Every face includes all the points along its sides, so neighbouring faces
    always share the same edges, however long the straight stretches are.
    """
    rows, cols = levels.shape
    # Level 0 is the bed, which surrounds the print and lies under it.
    cells = np.pad(levels[::-1].astype(np.int32) + 1, 1)
    z = np.r_[0, tops_mm]
    wide, deep = max(rows, cols) + 1, max(rows, cols, len(z)) + 1

    def key(a, b, c):
        return (np.asarray(a, np.int64) * wide + b) * deep + c

    # Flat tops: a stretch of equal cells, merged with the same stretch of the next rows.
    row, x0, x1 = _runs(cells[1:-1, 1:] != cells[1:-1, :-1])
    order = np.lexsort((row, x0))
    row, x0, x1 = row[order], x0[order], x1[order]
    top = cells[row + 1, x0 + 1]
    joined = ((row[1:] == row[:-1] + 1) & (x0[1:] == x0[:-1]) & (x1[1:] == x1[:-1]) & (top[1:] == top[:-1]))
    first = np.r_[True, ~joined]
    y0, y1, x0, x1, top = row[first], row[np.r_[~joined, True]] + 1, x0[first], x1[first], top[first]

    a, b, c, d = cells[:-1, :-1], cells[:-1, 1:], cells[1:, :-1], cells[1:, 1:]
    y, x = np.nonzero(~(((a == b) & (c == d)) | ((a == c) & (b == d))))
    points, level = np.divmod(np.unique(np.concatenate(
        [key(y, x, grid[y, x]) for grid in (a, b, c, d)] + [key(v, u, top) for v in (y0, y1) for u in (x0, x1)])), deep)
    y, x = np.divmod(points, wide)
    vertices = np.column_stack((x * size_mm[0] / cols, y * size_mm[1] / rows, z[level]))

    def sides(keys):
        order = np.argsort(keys)
        return lambda first, last: (keys[order], order, first, last)

    across, along, up = sides(key(level, y, x)), sides(key(level, x, y)), sides(key(y, x, level))

    triangles = [_fill(across(key(top, y0, x0), key(top, y0, x1)), along(key(top, x1, y0), key(top, x1, y1)),
                       along(key(top, x0, y0), key(top, x0, y1)), across(key(top, y1, x0), key(top, y1, x1)))[0]]
    o, w, h = (np.array([n]) for n in (0, cols, rows))  # the face on the bed
    triangles.append(_fill(across(key(o, o, o), key(o, o, w)), along(key(o, w, o), key(o, w, h)),
                           along(key(o, o, o), key(o, o, h)), across(key(o, h, o), key(o, h, w)))[0][:, ::-1])
    # Walls face the lower of the two cells they separate.
    for grid, side, corner, faces_low in (
            (cells[:, 1:-1], across, lambda line, at: (line, at), True),
            (cells[1:-1].T, along, lambda line, at: (at, line), False)):
        one, other = grid[:-1], grid[1:]
        turns = np.pad((one[:, 1:] != one[:, :-1]) | (other[:, 1:] != other[:, :-1]), ((0, 0), (1, 1)),
                       constant_values=True)
        line, start, stop = _runs(turns)
        p, q = one[line, start], other[line, start]
        wall = p != q
        line, start, stop, p, q = (v[wall] for v in (line, start, stop, p, q))
        lo, hi = np.minimum(p, q), np.maximum(p, q)
        new, face = _fill(side(key(lo, line, start), key(lo, line, stop)),
                          up(key(*corner(line, stop), lo), key(*corner(line, stop), hi)),
                          up(key(*corner(line, start), lo), key(*corner(line, start), hi)),
                          side(key(hi, line, start), key(hi, line, stop)))
        turned = ((p < q) != faces_low)[face]
        new[turned] = new[turned][:, ::-1]
        triangles.append(new)
    return vertices, np.concatenate(triangles)
