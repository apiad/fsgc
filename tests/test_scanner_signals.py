
import json
import os
import subprocess
import time
from pathlib import Path
import signal
import pytest
import shutil

def test_rust_scanner_signal_handling():
    """
    Verify that the Rust scanner handles SIGINT gracefully,
    shuts down, and outputs the final results.
    """
    binary_path = os.path.abspath(
        os.path.join("fsgc-scanner-rs", "target", "debug", "fsgc-scanner-rs")
    )
    
    test_dir = Path("test_signal_handling")
    if test_dir.exists():
        shutil.rmtree(test_dir)
    test_dir.mkdir(exist_ok=True)
    
    # Create a deeper structure to make the scan longer
    deep_path = test_dir
    for i in range(20): # Increased depth
        deep_path = deep_path / f"dir_{i}"
        deep_path.mkdir(exist_ok=True)
        (deep_path / f"file_{i}.txt").write_text("." * 1024, encoding='utf-8')

    process = subprocess.Popen(
        [binary_path, str(test_dir)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )

    # Allow the scanner to run for a short period
    time.sleep(1) # Increased sleep time

    # Send SIGINT to the process
    process.send_signal(signal.SIGINT)

    try:
        stdout, stderr = process.communicate(timeout=10) # Increased timeout
    except subprocess.TimeoutExpired:
        process.kill()
        stdout, stderr = process.communicate()
        pytest.fail(f"Process did not terminate after SIGINT. Stderr: {stderr}")

    assert process.returncode is not None, "Process did not terminate."
    
    lines = stdout.strip().splitlines()
    assert len(lines) > 0, f"Rust scanner produced no output. Stderr: {stderr}"

    try:
        # The second to last line should be the final snapshot
        final_snapshot = json.loads(lines[-2])
        assert final_snapshot.get("status") == "finished"
        
        # The last line should be the final result
        final_result = json.loads(lines[-1])
        assert "candidates" in final_result
        
    except (json.JSONDecodeError, IndexError) as e:
        pytest.fail(
            f"""Rust scanner did not produce valid final JSON output after SIGINT.
Error: {e}
Stdout:
{stdout}
Stderr:
{stderr}"""
        )
    finally:
        if test_dir.exists():
            shutil.rmtree(test_dir)
