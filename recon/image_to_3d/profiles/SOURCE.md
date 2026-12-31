# Image to 3D printer settings

The photo image builds its Bambu Lab settings from the [same OrcaSlicer source](https://github.com/chrisbennight/OrcaSlicer/tree/79d61e47701cf6517c4b1437a6a229a4140a6722/resources)
as the slicer. The Dockerfile verifies the archive before extracting
`profiles/BBL`, `profiles/BBL.json` and `flush/flush_data_dual_standard.txt`.
The [AGPL-3.0 license](../../../release/notices/orca/LICENSE-OrcaSlicer.txt)
applies to these profiles and purge data.

[The build script](../../build_image_profiles.py) resolves inherited presets for
each printer and nozzle, translates Orca names and array lengths to the
Bambu Studio format, and omits slicer-only settings. Machine commands come
from these presets. For local tests, run
`python3 recon/build_image_profiles.py <extracted-directory> recon/image_to_3d/profiles`
with the three inputs above side by side as in the Dockerfile.
