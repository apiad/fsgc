import asyncio
import json
import logging
import signal
from pathlib import Path
from typing import Any, AsyncGenerator

logger = logging.getLogger(__name__)

class RustScanner:
    def __init__(self, root: Path, signatures: list[Any] = None) -> None:
        self.root = root.resolve()
        self.signatures = signatures or []
        # Update this to use the actual installation path if necessary
        self.binary_path = Path("fsgc-scanner-rs/target/debug/fsgc-scanner-rs")

    async def scan(self) -> AsyncGenerator[dict[str, Any], None]:
        """
        Run the Rust scanner and stream snapshots.
        """
        cmd = [str(self.binary_path), str(self.root)]
        if self.signatures:
            cmd.extend(["--signatures", json.dumps(self.signatures)])
        
        process = await asyncio.create_subprocess_exec(
            *cmd,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )

        try:
            while True:
                line = await process.stdout.readline()
                if not line:
                    break
                
                # Parse JSON
                try:
                    data = json.loads(line.decode().strip())
                    yield data
                except json.JSONDecodeError:
                    continue # Should probably log this

        finally:
            # Send SIGINT to the process if it's still running
            if process.returncode is None:
                process.send_signal(signal.SIGINT)
                await process.wait()
