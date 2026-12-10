# Development

Prepare the locked environment once. Windows development uses Python 3.13,
uv, Rust, Make, and Node.js/npm. Installer builds also need NSIS.

```powershell
uv sync --frozen --extra mcp --python 3.13
git config --local core.hooksPath .githooks
make pre-push
```

| Check | Use |
| --- | --- |
| `make pre-push` | Fast, offline checks, documentation, public files, and retrieval contracts. The Git hook runs it for the outgoing commit. |
| `make verify` | Rust HTTP contract and test collection. Build the native API and core first. |
| `make test-frontend` | Frontend types and behavior. |
| `make test` | Python and native integration checks, including the pinned MCP SDK used by the sample servers. Build the frontend first and provide native binaries to exercise the associated scenarios. |
| `make test-mail` | Offline mail behavior. |

The full [Windows checks](../../.github/workflows/verify.yml) show which assets
are built and which environment variables point to them. In particular,
`LES_TEST_NATIVE_API` selects the Windows server build and `LES_TEST_EDGE_API`
selects the separate Edge build. Use the locked MCP extra for the subprocess
tests. Presence of a native asset determines whether its integration tests run.

For a local native smoke test on another platform, use that platform's API
and core binaries from the same commit. The PDF fixtures use the platform's
PDFium from the locked Python environment. The full `make test` suite uses
an installed Python 3.13, whose Unicode 15.1 tables serve as the independent
oracle, and checks the locked MCP test SDK before running the suite.
If you set `UV_PROJECT_ENVIRONMENT`, use an environment for this checkout.
Use `UV_NO_SYNC=1` only after preparing that environment with the sync command
above.

## Push and merge

Start with a branch. The local hook requires a clean checkout of the outgoing
commit and stops the push if any fast check fails. GitHub then runs Rust
formatting, Windows behavior, desktop builds, and frontend checks. Merge only
after the current pull request has a passing **LES merge gate**. A newer push
cancels the superseded PR run.

The rule for `main` should require a pull request and the **LES merge gate** on
an up-to-date revision. Native compilation and tests share the Cargo output,
profile, and path remapping. The package workflow checks the exact installer
separately. [Release procedure](../RELEASE_PROCEDURE.md).

### Iterating on the Windows API

For changes to search or local document readers, build only the API and use an
isolated test payload with the existing Tauri shell, runtime, static frontend,
and reader kit. Keep one Cargo target directory for this loop. In PowerShell,
with the locked dependency cache already available:

```powershell
$env:CARGO_INCREMENTAL = '0'
$env:CARGO_BUILD_JOBS = '4'
$env:CARGO_PROFILE_DEV_DEBUG = '0'
cargo build --offline --locked --manifest-path api/Cargo.toml
```

Use the development executable in the isolated payload and start it with a
test state. This is the fast iteration path. A release uses the remapped,
receipt-checked binaries and the installed acceptance tests.

The Windows 971 run spent 23m 30s building the native runtime and API, 21m 33s
staging the offline payload, and 31s creating the installers. The separate
verification job built the runtime and API again, and spent 13m 53s on the Word
and PDF table parsers. [Windows package timings](https://github.com/proovcme/LES/actions/runs/47543801481) · [Verification timings](https://github.com/proovcme/LES/actions/runs/47543804957).

For a shared build job, the package builder already accepts
`--native-runtime`, `--native-api`, and `--native-parsers`. Pass artifacts
from the selected Windows revision to both verification and packaging. Verify
the binary hash, build inputs, target and features before staging them. Keep
fresh-install and upgrade/rollback tests on the resulting installer. A
component cache for the standalone parsers should follow their Rust sources,
lockfile and toolchain. Currently their digest also includes the application
version and core source tree.

For retrieval changes, first inspect the actual request to the model. Compare
the selected dataset, excerpts, request count, source coordinates, and the
original opened from the answer. Run a new question and a question without
support as controls. A scripted provider exercises program behavior. Use a
live model to measure answer quality.
