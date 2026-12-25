.PHONY: build release test lint fmt check coverage msrv clean install release-patch release-minor release-major

# Minimum supported Rust version, read from Cargo.toml.
MSRV := $(shell sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)

build:
	cargo build

release:
	cargo build --release

test:
	cargo test

lint:
	cargo fmt -- --check
	cargo clippy -- -D warnings

fmt:
	cargo fmt

check: lint test

coverage:
	cargo tarpaulin --out xml

msrv:
	cargo +$(MSRV) check --locked --all-targets

clean:
	cargo clean

install: release
	cp target/release/n8nc ~/.local/bin/n8nc

release-patch:
	vership bump patch

release-minor:
	vership bump minor

release-major:
	vership bump major
