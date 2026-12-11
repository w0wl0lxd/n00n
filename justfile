# Justfile for n00n — https://github.com/casey/just

set shell := ["bash", "-euo", "pipefail", "-c"]
set windows-shell := ["pwsh.exe", "-NoLogo", "-Command"]

# Show available recipes
[group('meta')]
default:
    @just --list

# Validate justfile formatting and syntax
[group('meta')]
just-check:
    just --justfile {{ quote(justfile()) }} --fmt --unstable --check

# Build workspace binaries and libraries
[group('build')]
build *ARGS:
    cargo build {{ ARGS }}

# Run n00n
[group('build')]
run *ARGS:
    cargo run {{ ARGS }}

# Type-check all workspace targets without linking
[group('build')]
check *ARGS:
    cargo check --workspace --all-targets {{ ARGS }}

# Run workspace tests via cargo-nextest
[group('test')]
test *ARGS:
    cargo nextest run --workspace {{ ARGS }}

# Run Rust doctests (not executed by nextest)
[group('test')]
test-doc *ARGS:
    cargo test --doc --workspace {{ ARGS }}

# Run Clippy with warnings denied across all targets
[group('quality')]
lint:
    cargo clippy --all --all-targets -- -D warnings

# Apply Clippy auto-fixes across all targets
[group('quality')]
lint-fix:
    cargo clippy --all --all-targets --fix

# Check Rust and Lua formatting
[group('quality')]
fmt-check:
    cargo fmt --all -- --check
    stylua --check plugins/

# Format Rust and Lua sources
[group('quality')]
fmt:
    cargo fmt --all
    stylua plugins/

# Lint and type-check Python scripts (ruff + ty)
[group('quality')]
pylint:
    ruff check scripts/
    ty check scripts/

# Check for unused Cargo dependencies
[group('quality')]
machete:
    cargo machete

# Check dependency licenses, bans, and sources with cargo-deny
[group('security')]
deny:
    cargo deny --workspace check licenses bans sources

# Scan repository for leaked secrets with gitleaks
[group('security')]
secrets:
    gitleaks detect --source . --redact --no-banner --config .gitleaks.toml

# Check spelling with typos
[group('quality')]
typos:
    typos

# Lint YAML files with yamllint
[group('quality')]
yaml-lint:
    yamllint .

# Check generated Rustdoc for broken intra-doc links
[group('docs')]
rustdoc-check:
    RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --workspace --no-deps

# Regenerate site documentation via n00n-docgen
[group('docs')]
gen-docs:
    cargo run -p n00n-docgen

# Verify generated site documentation is up to date
[group('docs')]
gen-docs-check:
    cargo run -p n00n-docgen -- --check

# Alias for gen-docs
[group('docs')]
docs: gen-docs

# Alias for gen-docs-check
[group('docs')]
docs-check: gen-docs-check

# Aggregate changelog.d fragments into CHANGELOG.md (defaults to workspace version)
[group('release')]
changelog VERSION="":
    ./scripts/build-changelog.sh {{ quote(VERSION) }}

# Run full local CI gate (matches .github/workflows/rust.yml, python.yml, secrets.yml)
[group('quality')]
ci: fmt-check lint pylint test gen-docs-check machete secrets

# Verify workspace compilation without rustc caching wrappers (fresh target dir)
[group('quality')]
verify-clean:
    #!/usr/bin/env bash
    set -euo pipefail
    target_dir="$(mktemp -d "${TMPDIR:-/tmp}/n00n-verify-XXXXXX")"
    trap 'rm -rf "$target_dir"' EXIT
    RUSTC_WRAPPER="" CARGO_TARGET_DIR="$target_dir" cargo check --workspace --all-targets

# Provision mitmproxy venv for Cursor Connect traffic capture
[group('cursor')]
cursor-mitm-setup:
    mise run mitm-setup

# Capture Cursor Connect traffic via mitmproxy
[group('cursor')]
cursor-capture *ARGS:
    ./scripts/cursor_capture.sh {{ ARGS }}

# Run end-to-end Cursor Connect capture validation
[group('cursor')]
cursor-capture-e2e:
    ./scripts/cursor_capture_e2e.sh

# Export and validate a Cursor capture dump directory
[group('cursor')]
cursor-export DUMP:
    ./scripts/cursor_export_flows.sh {{ quote(DUMP) }}

# Run Cursor Connect frame fuzz tests
[group('cursor')]
cursor-fuzz-frames:
    cargo test -p n00n-providers --lib connect::tests::fuzz_ -- --nocapture

# Drive the team plugin across supervised/autonomous/swarm modes (needs `n00n auth`)
[group('tools')]
team-demo *ARGS:
    ./scripts/team_demo.sh {{ ARGS }}

# Deprecated alias for team-demo
[group('tools')]
almas-demo *ARGS:
    ./scripts/team_demo.sh {{ ARGS }}

# Install hk git hooks and clear legacy core.hooksPath
[group('tools')]
setup-git-hooks:
    git config --unset core.hooksPath 2>/dev/null || true
    hk install

# Check local codegraph CLI and index health
[group('tools')]
explore-health PROJECT=".":
    #!/usr/bin/env bash
    set -euo pipefail
    project={{ quote(PROJECT) }}
    echo "== codegraph =="
    if command -v codegraph >/dev/null 2>&1; then
        codegraph --version || true
    else
        echo "codegraph CLI: not installed"
    fi
    if [[ -d "$project/.codegraph" ]]; then
        echo "codegraph index: present"
    else
        echo "codegraph index: missing"
    fi

# Bump pinned nightly toolchain across rust-toolchain.toml and CI workflows (YYYY-MM-DD)
[group('release')]
bump-nightly DATE:
    #!/usr/bin/env bash
    set -euo pipefail
    date={{ quote(DATE) }}
    case "$date" in
      [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]) ;;
      *) echo "bump-nightly: expected DATE in YYYY-MM-DD form, got '$date'" >&2; exit 1 ;;
    esac
    perl -pi -e "s/nightly-\d{4}-\d{2}-\d{2}/nightly-$date/g" rust-toolchain.toml .github/workflows/benchmarks.yml .github/workflows/docs.yml .github/workflows/release.yml .github/workflows/rust.yml
    grep -q "nightly-$date" rust-toolchain.toml || { echo "bump-nightly: no pin matched; nothing was changed" >&2; exit 1; }
    echo "toolchain bumped to nightly-$date; run cargo check --workspace and fix any new clippy lints"
