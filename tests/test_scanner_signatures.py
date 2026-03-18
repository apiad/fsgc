import json
import os
import subprocess
from pathlib import Path

import pytest


def test_rust_scanner_signature_matching():
    """
    Verify that the Rust scanner can match signatures based on patterns.
    This test will initially fail as the signature matching logic is not fully implemented.
    """
    binary_path = os.path.abspath(os.path.join("fsgc-scanner-rs", "target", "debug", "fsgc-scanner-rs"))
    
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
        cwd=test_dir,  # Run from test_dir to ensure paths are relative
        capture_output=True,
        text=True,
        check=False,  # noqa: S603
    )

    assert result.returncode == 0, (
        f"Rust scanner exited with error code {result.returncode}. "
        f"Stderr: {result.stderr}"
    )

    # Check if any output was produced
    lines = result.stdout.strip().split("\n")
    assert len(lines) > 0, "Rust scanner produced no output."

    # Parse the output to check for matched signatures
    # The last line should be the FinalResult, the second to last is the final snapshot
    try:
        final_result = json.loads(lines[-1])
        assert "candidates" in final_result
        candidates = final_result["candidates"]
        
        # We expect at least 2 candidates: node_modules and build
        assert len(candidates) >= 2, f"Expected at least 2 candidates, found {len(candidates)}. Candidates: {candidates}"
        
        signature_names = [c["signature_name"] for c in candidates]
        assert "NodeModules" in signature_names
        assert "BuildOutput" in signature_names
        
        # Check that paths are correct (relative to test_dir)
        paths = [c["path"] for c in candidates]
        # Depending on how Rust scanner handles paths, they might be absolute or relative.
        # Given it's running in test_dir, they should match the names.
        assert any("node_modules" in p for p in paths)
        assert any("build" in p for p in paths)

    except json.JSONDecodeError:
        pytest.fail(f"Rust scanner final output is not valid JSON: {lines[-1]}")
    except AssertionError as e:
        pytest.fail(f"FinalResult assertion failed: {e}. Output lines: {lines}")
    finally:
        # Clean up dummy files and directories
        import shutil
        if test_dir.exists():
            shutil.rmtree(test_dir)

