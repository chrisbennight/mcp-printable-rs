"""Give every cell of the print grid one colour from the part of the picture it covers."""

import cv2
import numpy as np
from PIL import Image

from .detail import LINE

CONTRAST = 32  # RGB distance; compression changes flat colours by less
NEAR = 0.2  # of the distance between two colours: compression noise and soft edges
SOLID = 0.7  # share of the pixels around a drawn edge that have one of its two colours
AXES = ((0, 1), (1, 0), (1, 1), (1, -1))
STEPS = (0, 1, 2, -1, -2, 3, 4, -3, -4)  # cells; the first five are beside the cell


def _ridge(share, faint):
    """Whether a colour fills a cell more than the cells on both sides of it, as a thin line does.

    `share` holds the cell and then the cells at `STEPS` along each axis.
    """
    here, sides = share[:, :1], share[:, 1:5].reshape(len(AXES), 2, 2, -1)
    thin = (sides.min(2) <= here / 2) & (sides.max(2) <= 2 * here)
    return (here[0, 0] >= faint) & thin.all(1).any(0)


def to_grid(picture: np.ndarray, size: tuple[int, int]) -> tuple[np.ndarray, np.ndarray]:
    """Cell colours at `size` (width, height), and the width of drawn lines.

    The width is in cells and about right up to two. It is zero where the
    picture has no drawn edge.

    A cell takes the average colour it covers, which suits photographs. Where
    two solid colours meet in a hard edge, as in lettering, logos and line
    art, the cell takes one of the two instead, so no colour appears that the
    picture does not have. A lone line narrower than a cell keeps the cells it
    covers most, so it stays connected. Where thin strokes crowd together the
    average stays, because in-between tones then keep the shape of small
    letters and two colours alone cannot.
    """
    rows, cols = size[1], size[0]
    scale = np.array([picture.shape[0] / rows, picture.shape[1] / cols])
    resample = Image.Resampling.BOX if scale.max() > 1 else Image.Resampling.BICUBIC
    mean = np.asarray(Image.fromarray(picture).resize(size, resample))

    # Look one cell to each side, and far enough to pass a smoothed edge.
    reach = np.maximum(np.ceil(1.5 * scale).astype(int), 2)
    kernel = np.ones(2 * reach + 1, np.uint8)
    contrast = (cv2.dilate(picture, kernel) - cv2.erode(picture, kernel)).max(-1)
    centre = [((np.arange(n) + 0.5) * s).astype(int) for n, s in zip((rows, cols), scale)]
    y, x = np.nonzero(contrast[np.ix_(*centre)] >= CONTRAST)
    result, width = mean.copy(), np.zeros((rows, cols), np.float32)

    faint = 0.3 / max(1, scale.max())  # averaging many pixels removes noise
    crowded = np.zeros((rows, cols), bool)
    wy, wx = (v.ravel() for v in np.mgrid[-reach[0]:reach[0] + 1, -reach[1]:reach[1] + 1])
    chunk = max(1, 2**22 // len(wy))
    for start in range(0, len(y), chunk):
        cy, cx = y[start:start+chunk], x[start:start+chunk]
        near = picture[(centre[0][cy, None] + wy).clip(0, picture.shape[0] - 1),
                       (centre[1][cx, None] + wx).clip(0, picture.shape[1] - 1)].astype(np.float32)
        cell = np.arange(len(cy))

        def away(colour):
            return np.linalg.norm(near - colour[:, None], axis=-1)

        # The two colours are the pixels farthest apart, then the most typical pixel like each.
        one = near[cell, away(near.mean(1)).argmax(1)]
        two = near[cell, away(one).argmax(1)]
        apart = np.linalg.norm(two - one, axis=-1)
        pair, solid = [], 0
        for colour in (one, two):
            like = away(colour) < NEAR * apart[:, None]
            middle = (near * like[..., None]).sum(1) / np.maximum(like.sum(1), 1)[:, None]
            pair.append(near[cell, np.where(like, away(middle), np.inf).argmin(1)])
            solid += like.mean(1)
        one, two = pair
        step = two - one
        share = np.stack([((mean[(cy + i * k).clip(0, rows - 1), (cx + j * k).clip(0, cols - 1)] - one) * step).sum(-1)
                          for i, j in AXES for k in STEPS]) / np.maximum((step**2).sum(-1), 1)
        share = share.clip(0, 1).reshape(len(AXES), len(STEPS), -1)
        second = share[0, 0] > 0.5
        second = np.where(second, ~_ridge(1 - share, faint), _ridge(share, faint))
        hard = (solid >= SOLID) & (np.linalg.norm(step, axis=-1) >= CONTRAST)
        # A third colour, as in an outline between two others, is no mix of the two.
        rest = np.linalg.norm(mean[cy, cx] - one - share[0, 0][:, None] * step, axis=-1)
        third = hard & (rest > NEAR * np.linalg.norm(step, axis=-1))
        width[cy[third], cx[third]] = LINE
        hard &= ~third
        # A cell inside one solid part keeps its own colour.
        picked = np.where(second[:, None], two, one)
        result[cy[hard], cx[hard]] = picked[hard].astype(np.uint8)
        own = np.where(second, share, 1 - share)
        here, across = own[:, :5].sum(1), own.sum(1)
        width[cy[hard], cx[hard]] = here.min(0)[hard]
        # A line alone has nothing else of its colour close by, and at least
        # half of it in one cell. A row of tiny letters is spread more thinly.
        lone = (here < LINE) & (across - here < 0.5) & (own.max(1) >= 0.45 * across)
        crowded[cy[hard], cx[hard]] = ~lone.any(0)[hard]
    crowded = cv2.dilate((crowded & (width < LINE)).astype(np.uint8), np.ones((4 * LINE + 1,) * 2, np.uint8)) > 0
    result[crowded] = mean[crowded]
    # Sharpen photographs, but not where that would leave a halo around a drawn edge.
    photo = cv2.dilate((width > 0).astype(np.uint8), np.ones((2 * LINE + 1,) * 2, np.uint8)) == 0
    result[photo] = np.asarray(Image.fromarray(picture).resize(size, Image.Resampling.LANCZOS))[photo]
    return result, width
