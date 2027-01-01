# Licenses and bundled software

The [root MIT license](LICENSE) covers first-party source. It does not replace
the licenses of dependencies, fonts, or programs installed in the images.
Preserve the existing authorship and copyright notices when distributing source
or binaries.

| Component | Distribution boundary and notice location |
| --- | --- |
| Rust dependencies | Versions are recorded in `Cargo.lock`; each crate retains its declared license and upstream notices. Native dependencies linked by crates are also part of the binary inventory. |
| CadQuery and native CAD dependencies | Versions are recorded in `cad/requirements.txt`; installed distribution metadata and bundled license files belong to the CAD image inventory. Retain the notices and required source for the exact packages distributed. |
| Photo reconstruction runtime | PyTorch built for CUDA 13.0 with the NVIDIA CUDA runtime libraries it depends on, torchvision, timm, MediaPipe, Hugging Face diffusers and transformers, fast-simplification and their dependencies are recorded in `Dockerfile` and `recon/requirements.txt`; installed distribution metadata and bundled license files belong to the reconstruction image inventory. The depth runtime follows the inference procedure of Marigold V2 (Apache-2.0) and reads operator-supplied Qwen-Image-Edit-2509 and Marigold V2 weights (both Apache-2.0), which are not part of the image. Object generation follows the network definitions of Pixal3D and TRELLIS.2 (both MIT) and NAF (Apache-2.0), uses DINOv3 through Hugging Face transformers (Apache-2.0), and removes backgrounds with BiRefNet's network code (MIT), downloaded unmodified at a checksum-pinned revision; `recon/NOTICE` carries its license. The Pixal3D, DINOv3, NAF and BiRefNet weights are operator-supplied and not part of the image. OpenCV is built in `Dockerfile` from the hash-pinned opencv-python source with core and image processing only, and its Apache-2.0 license is installed with it. MediaPipe's face landmarker and multiclass selfie segmenter models are checksum-pinned in `Dockerfile` and are Apache-2.0 licensed. Photograph geometry copies the model code of MoGe, utils3d-moge and FlexGEMM (MIT), Depth Pro 2 (Apple sample code licence) and Depth Anything 3 (Apache-2.0) at pinned revisions; `recon/NOTICE` lists them, and their weights are downloaded at run time from pinned sources and are not part of the image. Network checkpoints are operator-supplied and are not part of the image. |
| Image to 3D filament table | Bambu Lab filament colours, transmission distances and fitted absorption values from OrcaSlicer, [filamentcolors.xyz](https://filamentcolors.xyz/), [3D Filament Profiles](https://3dfilamentprofiles.com/) and [ChromaPrint3D](https://github.com/Neroued/ChromaPrint3D). The [table](recon/image_to_3d/filaments.json) gives the source of each value. |
| Image to 3D printer profiles | The photo worker includes Bambu Lab profiles and purge data adapted from the pinned OrcaSlicer source. See the [source and changes](recon/image_to_3d/profiles/SOURCE.md) and [AGPL-3.0 license](release/notices/orca/LICENSE-OrcaSlicer.txt). |
| OrcaSlicer | The fork AppImage is checksum-pinned in `Dockerfile`, with corresponding source at [the fork revision](https://github.com/chrisbennight/OrcaSlicer/tree/79d61e47701cf6517c4b1437a6a229a4140a6722). It is based on upstream 2.5.4 and adds native workspace capture. Retain its AGPL-3.0 license material, exact corresponding source, and build dependencies. The optional web resources are removed from the headless image; record that packaging change with the release materials. |
| CPython | The headless slicer image replaces Orca's bundled interpreter and shared library with CPython 3.12.16 from the digest-pinned Docker Official Image. The image retains the release's license at `/opt/orca/lib/python/lib/python3.12/LICENSE.txt`. [CPython source release](https://www.python.org/downloads/release/python-31216/) |
| PyYAML | MIT-licensed repository policy tooling, installed from `requirements-tooling.txt`; not a runtime or direct-client dependency. |
| Tree-sitter Python bindings and C++ grammar | MIT-licensed setting-definition generation tooling from [py-tree-sitter](https://github.com/tree-sitter/py-tree-sitter) and [tree-sitter-cpp](https://github.com/tree-sitter/tree-sitter-cpp), pinned in `requirements-tooling.txt`. The service reads generated facts and does not load these packages at runtime. Retain their installed license metadata when distributing the tooling. |
| Fira font | Embedded by `printable-imaging`; SIL Open Font License 1.1, with the Mozilla Foundation and Telefonica attribution in the [bundled notice](crates/printable-imaging/assets/LICENSE-Fira-OFL.txt). |
| Blender | The official archive is checksum-pinned in `blender/Dockerfile`; retain its bundled licenses and corresponding source for the exact redistributed version. See [Blender's licensing guidance](https://www.blender.org/about/license/). |
| Blender add-on | First-party MIT source is included in the image. Use with Blender must also respect Blender's GPL distribution requirements; this does not relicense unrelated Rust source. |
| urllib3, certifi and docutils | The pinned wheels replace Blender's bundled copies. Their installed distribution metadata includes their licenses. |
| VirtualGL | The pinned Debian package retains its own license files under its installed documentation paths. |
| OpenSCAD, FFmpeg, x264, Xvfb, fonts, and Debian libraries | Installed package versions and `/usr/share/doc/*/copyright` determine the actual inventory and notices for each image. They are not all under one license. |

The server invokes OpenSCAD and FFmpeg as subprocesses. The packaged video
encoder uses `libx264`; do not describe this FFmpeg build as an LGPL-only build.
FFmpeg explains how optional GPL components affect its license in its
[official legal guidance](https://www.ffmpeg.org/legal.html).

The server image carries the first-party MIT text and Fira notice under
`/usr/share/doc/printable/`. The Blender, CAD, slicer, and reconstruction images carry the first-party MIT
text at the same location and retain their dependencies' own license material.
The reconstruction image also carries `NOTICE-recon`, which records the source
and license of the bundled face landmarker model, of its OpenCV build and of
BiRefNet's network code.
Do not strip upstream documentation directories when reducing image size.

## Binary release obligations

For each release, retain the source revision, lockfile,
Dockerfiles, exact image digests, package inventory, applicable license texts,
and the corresponding source and build material required by the components
actually shipped. Provide recipients access alongside the binaries. An SBOM or
a link to an upstream home page alone does not provide corresponding source.

Debian repositories can change between builds, so a checked-in Dockerfile does
not establish byte-for-byte reproducibility or identify every installed package
version. Capture evidence from the exact candidate images. Match Debian source
package versions to their binary versions, including distribution patches;
retain Blender's exact source and any changes; include vendored native sources
used by Rust crates where their license requires them.

Provide these materials for the exact images distributed. GPU tests do not
establish license compliance. These notes describe component boundaries and
distribution requirements, not a blanket legal certification.
