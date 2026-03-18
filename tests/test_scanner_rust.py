import json
import os
import subprocess


def test_rust_scanner_outputs_json():
    """Verify that the rust scanner binary outputs valid JSON."""
    binary_path = os.path.join("fsgc-scanner-rs", "target", "debug", "fsgc-scanner-rs")
    result = subprocess.run([binary_path], capture_output=True, text=True, check=False)  # noqa: S603
    assert result.returncode == 0
    # Try to parse the first line as JSON
    lines = result.stdout.strip().split("\n")
    assert len(lines) > 0, "No output from scanner"
    json.loads(lines[0])
