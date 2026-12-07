"""Drive the installed CLI through a Linux PTY with no command-line options."""

import os
from pathlib import Path
import py_compile
import shlex
import subprocess
import sys
import tempfile
import time


def review(cli, project, keys):
    return subprocess.run(
        ["script", "-qec", shlex.quote(str(cli)), "/dev/null"],
        input=keys, text=True, cwd=project, capture_output=True, check=True, timeout=30
    ).stdout


def main():
    cli = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory() as tmp:
        project = Path(tmp)
        env = project / ".venv"
        env.mkdir()
        (env / "pyvenv.cfg").touch()
        source = env / "model.py"
        source.write_text("answer = 42\n")
        cache = Path(py_compile.compile(str(source), doraise=True))
        damaged = cache.with_name(cache.name.replace("model.", "custom."))
        damaged.write_bytes(b"keep this custom file")
        (env / "custom.py").write_text("answer = 99\n")
        old = int(time.time()) - 10 * 86400
        for path in (cache, damaged):
            os.utime(path, (old, old))
        (project / "package.json").write_text("{}")
        (project / "node_modules").mkdir()
        output = review(cli, project, "\n")
        assert "Exploring" in output and "Review" in output and "node_modules" in output, output
        assert "Kept all files." in output and cache.exists(), output
        assert "Kept all files." in review(cli, project, "1\nn\n")
        assert cache.exists()
        output = review(cli, project, "1\ny\n")
        assert "Removed 1 of 2 selected bytecode files." in output, output
        assert not cache.exists() and damaged.read_bytes() == b"keep this custom file"
        assert source.read_text() == "answer = 42\n"
    print("Terminal review passed: preview, cancellation, verified deletion and refusal.")


if __name__ == "__main__":
    main()
