# Continuous integration

The [CI workflow](../.github/workflows/ci.yml) runs on pull requests and pushes
to `main`, and can be started by hand. A manual run on `main` also publishes the
commit's images if they are not published yet; on any other branch it only tests.
All jobs use GitHub-hosted Linux/amd64 runners; no GPU or private network is needed.

Jobs retain their check names and select work from the Git merge-base diff on a
pull request or the push diff on `main`. Rust, addon Python, repository scripts,
documentation, workflow syntax, the confined-source fuzzer, and the matching
image set each use their actual inputs. Documentation-only changes skip Rust,
fuzz tooling and container builds. Rust test-only changes run source tests
without rebuilding runtime images. Manual runs select all checks, except that a run
for an already published `main` commit ends after finding its images. Skipped work
does not establish coverage for that component.

- Source checks run Rust formatting, lint and tests, Python tests, documentation
  validation, and shell checks.
- Workflow validation checks GitHub Actions syntax.
- Fuzz smoke exercises the confined OpenSCAD source gate when its source,
  dependency graph, fuzz inputs or CI configuration changes.
- Container integration builds the server, Blender, CAD, slicer and photo
  reconstruction images together from [docker-bake.hcl](../docker-bake.hcl)
  and exercises native geometry, slicing, notices, installation, recovery,
  views and isolated rendering with software graphics. On pull requests with image
  inputs, it also scans the tested image IDs against the release security policy
  before the check passes. The `dependency-security-scans` artifact retains the
  reports and policy inputs, including completed scans from a rejected candidate.
- On a main-branch push with image inputs, publication waits for every check,
  scans the tested images, and publishes them without rebuilding. See
  [releases](releases.md).

Pull-request jobs cannot publish images or trigger production deployment.
Deployment belongs to the installation's configuration repository.

The installation test starts the same `compose.yaml` that users run without a
GPU. It isolates the project name, port, network and storage, renders live views
with one sample, and records the time of one default EEVEE and one default Cycles
still in the `discovery-evidence` artifact. Source checks confirm that
`compose.gpu.yaml` changes only GPU settings. Passing software-rendering tests does not claim GPU performance or compatibility with every driver.
Optional GPU diagnostics do not block release publication.

For local checks, use the [contributor commands](../CONTRIBUTING.md#development-setup).
`scripts/smoke-blender-cpu <image>` exercises an existing Blender image's bridge
capabilities without a GPU. `scripts/smoke-release-pair` checks the paired
server workflow; it also needs the server image and the external
`printable-smoke` executable. Set `PRINTABLE_SMOKE_SHADER_CACHE` to an absolute
directory writable by uid 10001 to keep compiled shaders between runs.

## Caching

Main-branch builds do not read the Docker layer cache, so every published image
installs current packages. They store their layers in the GitHub Actions cache,
and pull requests reuse those layers for unchanged stages. The Rust build stage
copies only the workspace and the files its sources embed, so add-on, worker
script and documentation changes reuse the compiled binaries. Source checks
likewise reuse Rust dependencies that main compiled.

Except for the installation test's background jobs, software-rendered Blender
containers render one EEVEE sample through `PRINTABLE_BLENDER_EEVEE_SAMPLES=1`. These tests check workflow and bridge
contracts, not image quality. The container job also shares Mesa's compiled
shader cache between Blender containers, and main stores it for later runs.
