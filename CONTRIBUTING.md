# Contributing to CropLoop

Thanks for your interest. CropLoop is a tiny, frame-first,
direct-to-GIF screen recorder, free and open source under the
**AGPL-3.0-or-later** (see [LICENSE](LICENSE)). Contributions are
accepted under the same licence.

## Developer Certificate of Origin (DCO)

CropLoop uses the [Developer Certificate of Origin](https://developercertificate.org/)
instead of a CLA. By signing off your commits you certify that you
wrote the contribution, or otherwise have the right to submit it
under the project's licence. There is no copyright assignment.

Sign off every commit:

```sh
git commit -s -m "Describe the change"
```

This adds a `Signed-off-by: Your Name <your@email>` line. Please use
your real name and a reachable email address.

## How work is organised

CropLoop is built in staged milestones with review gates —
see [docs/PLAN.md](docs/PLAN.md) for scope, budgets and staged
delivery, and [docs/WINDOWS_BETA_PLAN.md](docs/WINDOWS_BETA_PLAN.md)
for the current stage. Work in a later milestone does not start
before the previous gate passes, so before starting anything large,
open an issue to check it fits the current stage and scope. Small
fixes, tests and documentation improvements are always welcome.

GIF only is a deliberate scope decision, as is local-only operation
(no telemetry, no account, no network use); proposals that change
those need discussion in an issue first.

All changes land through pull requests with automated review and
CI tests on every PR; there are no direct pushes to `main`.
External contributions arrive as pull requests from a fork, with
DCO sign-off, and are reviewed before merging.

## Building and testing

You need a stable Rust toolchain (with `rustfmt` and `clippy`) and
Node.js 22+ for the frontend. The engine crates
(`crates/croploop-core`, `-capture`, `-encode`, `-spool`, `-frame`,
`-session`) have no Tauri dependency and build and test on any
platform; the app crate in `src-tauri/` is Windows-first for now.

```sh
# Format check (CI runs this)
cargo fmt --all --check

# Lint the engine crates (CI treats warnings as errors)
cargo clippy \
  -p croploop-core -p croploop-capture \
  -p croploop-encode -p croploop-spool -p croploop-frame \
  -p croploop-session --all-targets -- -D warnings

# Test the engine crates
cargo test \
  -p croploop-core -p croploop-capture \
  -p croploop-encode -p croploop-spool -p croploop-frame \
  -p croploop-session

# End-to-end smoke test (synthetic source -> spool -> GIF)
cargo run --release -p croploop-session --example smoke

# Frontend typecheck + build
npm ci
npm run build
```

On Windows you can additionally lint and build the app crate:

```sh
cargo clippy -p croploop --all-targets -- -D warnings
npx tauri build --no-bundle
```

Please make sure formatting, clippy and the engine tests pass before
submitting, and add tests for behaviour changes where practical.

## Reporting bugs and requesting features

Use the GitHub issue templates. For bugs, include your CropLoop and
Windows versions, steps to reproduce, and your display setup — and
please do not attach recordings containing sensitive content. See
[docs/BETA.md](docs/BETA.md) for the beta tester guide and the known
limitations list.
