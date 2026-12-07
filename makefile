.PHONY: all test lint format docs-serve docs-deploy

all: format lint test

test:
	@uv run pytest

lint:
	@uv run ruff check .
	@uv run ruff format --check .
	@uv run mypy src/

format:
	@uv run ruff check --fix .
	@uv run ruff format .

docs-serve:
	@uv run mkdocs serve

docs-deploy:
	@uv run mkdocs gh-deploy --force

.PHONY: rust-build rust-check rust-test

rust-build:
	cargo build --locked --release --manifest-path rust/Cargo.toml

rust-check:
	cargo fmt --manifest-path rust/Cargo.toml -- --check
	cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings

rust-test:
	/usr/bin/python3 -B rust/tests/public_transport.py
	/usr/bin/python3 -B rust/tests/github_transport.py
	cargo test --locked --manifest-path rust/Cargo.toml

.PHONY: rust-public-test

rust-public-test: rust-build
	@set -eu; target="$${CARGO_TARGET_DIR:-rust/target}"; \
	  installed=$$(mktemp -d); trap 'rm -rf -- "$$installed"' EXIT; \
	  install "$$target/release/fsgc" "$$installed/fsgc"; \
	  uv run --isolated --no-project --with huggingface-hub==2.6.0 \
	    python rust/tests/public_roundtrip.py "$$installed/fsgc"

.PHONY: rust-github-test

rust-github-test: rust-build
	@set -eu; target="$${CARGO_TARGET_DIR:-rust/target}"; \
	  installed=$$(mktemp -d); trap 'rm -rf -- "$$installed"' EXIT; \
	  install "$$target/release/fsgc" "$$installed/fsgc"; \
	  set -- "$$installed/fsgc"; \
	  if [ "$${FSGC_GIT_CRASH_TEST:-}" = 1 ]; then \
	    $(CC) -std=gnu11 -Wall -Wextra -Werror -shared -fPIC \
	      rust/tests/github_crash.c -o "$$installed/github_crash.so" -ldl; \
	    set -- "$$@" "$$installed/github_crash.so"; \
	  fi; \
	  /usr/bin/python3 rust/tests/github_roundtrip.py "$$@"

.PHONY: rust-downloads-test

rust-downloads-test: rust-build
	@set -eu; target="$${CARGO_TARGET_DIR:-rust/target}"; \
	  installed=$$(mktemp -d); trap 'rm -rf -- "$$installed"' EXIT; \
	  install "$$target/release/fsgc" "$$installed/fsgc"; \
	  /usr/bin/python3 rust/tests/downloads_roundtrip.py "$$installed/fsgc"

.PHONY: rust-executor-test

rust-executor-test: rust-build
	@set -eu; target="$${CARGO_TARGET_DIR:-rust/target}"; \
	  installed=$$(mktemp -d "$$PWD/fsgc-test.XXXXXXXX"); trap 'rm -rf -- "$$installed"' EXIT; \
	  install "$$target/release/fsgc" "$$installed/fsgc"; \
	  test_dir=$$(mktemp -d "$$PWD/fsgc-test.XXXXXXXX"); trap 'rm -rf -- "$$installed" "$$test_dir"' EXIT; \
	  sudo -n unshare --mount --propagation private /bin/bash \
	    "$$PWD/rust/tests/executor_volume.sh" "$$installed/fsgc" \
	    "$$PWD/rust/tests/executor_volume.py" "$$(id -u)" "$$(id -g)" "$$test_dir"

.PHONY: rust-stream-test

rust-stream-test: rust-build
	@set -eu; target="$${CARGO_TARGET_DIR:-rust/target}"; \
	  installed=$$(mktemp -d); trap 'rm -rf -- "$$installed"' EXIT; \
	  install "$$target/release/fsgc" "$$installed/fsgc"; \
	  TMPDIR="$$installed" /usr/bin/python3 rust/tests/installed_scan.py "$$installed/fsgc" --stream-only

.PHONY: rust-review-test

rust-review-test: rust-build
	@set -eu; target="$${CARGO_TARGET_DIR:-rust/target}"; \
	  installed=$$(mktemp -d); trap 'rm -rf -- "$$installed"' EXIT; \
	  install "$$target/release/fsgc" "$$installed/fsgc"; \
	  /usr/bin/python3 -B rust/tests/final_review.py "$$installed/fsgc" && \
	  /usr/bin/python3 -B rust/tests/terminal_review.py "$$installed/fsgc"
