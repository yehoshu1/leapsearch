default:
    @just --list

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

check:
    cargo check --workspace --all-targets

clippy:
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo nextest run --workspace

test-ui:
    cargo nextest run -p leapsearch-ui

build:
    cargo build --release --locked -p leapsearch-ui

run:
    cargo run -p leapsearch-ui

run-tray:
    cargo run -p leapsearch-ui -- --tray

bench:
    cargo bench -p leapsearch-index --bench layout

bench-query:
    cargo bench -p leapsearch-query --bench query

package-deb:
    bash packaging/build-deb.sh

package-rpm label="fedora":
    bash packaging/build-rpm.sh {{label}}

package-arch:
    bash packaging/build-arch.sh

package-appimage:
    bash packaging/build-appimage.sh

package-tarball:
    bash packaging/build-tarball.sh

ci: fmt-check check clippy test
    @echo "CI checks passed"
