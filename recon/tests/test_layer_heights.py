"""Check how thin layers are joined into the heights that are printed."""

import unittest

import numpy as np
from skimage.color import deltaE_ciede2000, rgb2lab

from image_to_3d.filaments import resolve
from image_to_3d.picker import JOIN_LOSS, StackModel, join_layers


def errors(colours, tops):
    return deltaE_ciede2000(*np.broadcast_arrays(colours[:, None], tops[None]))


class LayerHeights(unittest.TestCase):
    def test_a_small_face_keeps_its_colours_while_unneeded_layers_join(self):
        names = ["White", "Black", "Magenta", "Yellow"]
        model = StackModel(resolve([{"name": n} for n in names], "PLA", "auto")[0])
        spools = np.repeat([0, 1, 2, 3, 0], [20, 4, 12, 12, 12])
        thin = np.r_[0.2, np.full(59, 0.04)]
        # One plain background colour, and a few cells of skin, lips and eyes.
        face = np.array([[238, 238, 235], [224, 172, 140], [214, 158, 126], [180, 60, 70], [60, 40, 35], [20, 18, 18]])
        colours = rgb2lab(face[None] / 255)[0]
        before = errors(colours, rgb2lab(model.tables(spools[None], thin))[0])
        kept, heights, best = join_layers(before.copy(), spools, thin, 0.28)
        after = errors(colours, rgb2lab(model.tables(spools[kept][None], heights))[0])
        self.assertLessEqual((after.min(1) - before.min(1)).max(), JOIN_LOSS + 1e-6)
        np.testing.assert_array_equal(best, after.argmin(1))
        self.assertLess(len(kept), 30)
        self.assertEqual(heights[0], 0.2)
        self.assertTrue((heights[1:] >= 0.04).all() and (heights <= 0.28).all())
        self.assertGreater(len(set(heights[1:])), 1)
        # The remaining tops are where they were, so filament changes stay in place.
        np.testing.assert_allclose(np.cumsum(heights), np.cumsum(thin)[kept], atol=1e-6)

    def test_layers_join_only_within_a_filament_and_the_nozzle_range(self):
        error = np.full((2, 400), 50.0)
        error[0, 0] = error[1, 399] = 0
        spools = np.repeat([0, 1], [3, 397])
        kept, heights, _ = join_layers(error, spools, np.full(400, 0.04), 0.14)
        self.assertEqual(kept[[0, 1, -1]].tolist(), [0, 2, 399])
        self.assertEqual(heights.max(), 0.12)
        self.assertAlmostEqual(heights.sum(), 16)

    def test_layers_above_the_last_needed_one_are_dropped(self):
        error = np.array([[0.0, 9, 9, 9], [9, 0.5, 9, 0]])
        kept, heights, _ = join_layers(error, np.array([0, 0, 1, 2]), np.full(4, 0.08), 0.28)
        self.assertEqual((kept.tolist(), heights.tolist()), ([0, 1], [0.08, 0.08]))


if __name__ == "__main__":
    unittest.main()
