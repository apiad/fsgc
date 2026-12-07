.PHONY: build check test
build:
	cargo build --locked --release
check:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
test:
	cargo test --locked
