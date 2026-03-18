.PHONY: all test lint format docs-serve docs-deploy build-rust

all: build-rust format lint test

build-rust:
	@cd fsgc-scanner-rs && cargo build

test: build-rust
	@uv run pytest

lint:
	@uv run ruff check .
	@uv run ruff format --check .

format:
	@uv run ruff check --fix .
	@uv run ruff format .

docs-serve:
	@uv run mkdocs serve

docs-deploy:
	@uv run mkdocs gh-deploy --force
