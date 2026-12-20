# CI and merge checks

The GitHub Actions workflow runs syntax, workflow-lint, and build/smoke checks
as independent jobs. The aggregate check is **CI / required**; it fails if
either job fails or is cancelled. CI runs on pushes, pull requests, and manual
dispatches. Pull-request runs receive only read access to repository contents.

The workflow lints its own Actions YAML with pinned actionlint, checks shell,
Python, and Node syntax, builds and smoke-tests the zero-dependency Rust daemon,
and runs Rust tests plus Clippy with warnings denied. The formatting check is
not yet a gate because the existing Rust source does not pass `cargo fmt
--check`; this CI change deliberately does not reformat unrelated application
code.

No branch protection was changed by this patch. If a repository maintainer
chooses to protect `main`, require a pull request and the **CI / required**
check, require the branch to be up to date, and disallow force-pushes and
deletion. This session cannot configure branch protection because its GitHub
integration has administration read permission only.
