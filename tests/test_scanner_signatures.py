import pytest
import subprocess
import os
import json
from pathlib import Path

def test_rust_scanner_signature_matching():
    """
    Verify that the Rust scanner can match signatures based on patterns.
    This test will initially fail as the signature matching logic is not fully implemented.
    """
    binary_path = os.path.join("fsgc-scanner-rs", "target", "debug", "fsgc-scanner-rs")
    
    # Create dummy directories and files for testing
    test_dir = Path("test_signature_matching")
    test_dir.mkdir(exist_ok=True)
    (test_dir / "node_modules").mkdir(exist_ok=True)
    (test_dir / "node_modules" / "package.json").write_text("{}", encoding='utf-8')
    (test_dir / "build").mkdir(exist_ok=True)
    (test_dir / "build" / "output.log").write_text("{}", encoding='utf-8')
    (test_dir / "file.txt").write_text("some content", encoding='utf-8')

    # Define a simple signature for testing
    # This will be passed as a command line argument for now
    signatures_json = json.dumps([{
        "name": "NodeModules",
        "pattern": "**/node_modules",
        "priority": 0.9,
        "min_age_days": 0,
        "sentinels": []
    }, {
        "name": "BuildOutput",
        "pattern": "**/build",
        "priority": 0.7,
        "min_age_days": 0,
        "sentinels": []
    }])

    # Run the Rust scanner with the signature argument
    # For now, we expect it to exit cleanly and produce some output
    # The specific check for signature matching will be on the output later
    result = subprocess.run(
        [binary_path, "--signatures", signatures_json],
        cwd=test_dir, # Run from test_dir to ensure paths are relative
        capture_output=True,
        text=True,
        check=False # Don't raise exception on non-zero exit code yet
    )

    assert result.returncode == 0, f"Rust scanner exited with error code {result.returncode}. Stderr: {result.stderr}"

    # Check if any output was produced
    lines = result.stdout.strip().split("\n")
    assert len(lines) > 0, "Rust scanner produced no output."

    # Parse the output to check for matched signatures (this part will fail initially)
    try:
        snapshot = json.loads(lines[0])
        assert "signature_name" in snapshot # This is a placeholder assertion
        # A real check would involve inspecting the scanned nodes and their assigned signatures
    except json.JSONDecodeError:
        pytest.fail(f"Rust scanner output is not valid JSON: {lines[0]}")
    except AssertionError as e:
        pytest.fail(f"Snapshot assertion failed: {e}. Snapshot: {snapshot}")
    finally:
        # Clean up dummy files and directories
        import shutil
        shutil.rmtree(test_dir)

