import pytest
import subprocess
import os

def test_rust_scanner_binary_exists():
    """Verify that the rust scanner binary exists."""
    # This is expected to fail initially
    binary_path = os.path.join("fsgc-scanner-rs", "target", "debug", "fsgc-scanner-rs")
    assert os.path.exists(binary_path), f"Rust scanner binary not found at {binary_path}"
