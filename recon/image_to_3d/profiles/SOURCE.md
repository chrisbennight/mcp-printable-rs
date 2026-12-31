# Source of these files

Published Bambu Lab printer profiles, version 02.08.00.16, as shipped in
OrcaSlicer **v2.5.1**, commit `eef7710cb102fdb51a9bcdbd9efd61047f44774a`
(https://github.com/OrcaSlicer/OrcaSlicer, `resources/profiles/BBL` and
`resources/flush/flush_data_dual_standard.txt`). Licence: GNU AGPL 3.0, as the
rest of OrcaSlicer. The profiles in v2.5.4 are the same.

Each entry in `profiles.json` holds one printer and nozzle with every inherited
setting filled in. The values are unchanged. What differs from the published
files: the few settings OrcaSlicer renamed carry Bambu Studio's names again,
settings only OrcaSlicer has are left out, filament values published once are
repeated for each nozzle type where Bambu Studio stores one per type, and one
P2S offset is written `0x0` instead of `0X0`. The preset names are inside each entry. The
machine start, end and filament-change G-code comes from these profiles, not
from any downloaded print file.
