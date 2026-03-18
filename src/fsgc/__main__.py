import asyncio
import datetime
import os
import shutil
import time
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Annotated, Any

import typer
from rich.console import Console
from rich.live import Live
from rich.text import Text
from rich.tree import Tree

from fsgc.aggregator import group_by_signature, summarize_tree
from fsgc.config import SignatureManager
from fsgc.engine import HeuristicEngine
from fsgc.scanner import DirectoryNode, Scanner
from fsgc.trail import GCTrail
from fsgc.ui.formatter import format_size, format_speed, render_summary_tree
from fsgc.ui.prompt import prompt_confirm_action, prompt_for_deletion

app = typer.Typer(name="fsgc", help="Heuristic-based filesystem scanner and garbage collector.")
console = Console()


def sweep(selected_groups: list[dict[str, Any]], dry_run: bool = True) -> None:
    """
    Perform the actual or simulated deletion of selected garbage nodes.
    """
    total_reclaimed = 0

    for group in selected_groups:
        console.print(f"\n[bold]Collecting: {group['name']}[/]")
        for node in group["nodes"]:
            if dry_run:
                console.print(
                    f"[yellow]DRY RUN:[/] Would delete {node.path} ({format_size(node.size)})"
                )
                total_reclaimed += node.size
            else:
                try:
                    if node.path.is_dir():
                        shutil.rmtree(node.path)
                    else:
                        node.path.unlink()
                    console.print(f"[green]Deleted:[/] {node.path}")
                    total_reclaimed += node.size
                except Exception as e:
                    console.print(f"[red]Error deleting {node.path}: {e}[/]")

    status = "Simulated" if dry_run else "Successfully"
    console.print(f"\n[bold green]{status} reclaimed {format_size(total_reclaimed)}![/]")


DEFAULT_WORKERS = min(32, (os.cpu_count() or 1) * 4)


def _do_scan(
    path: Path,
    dry_run: bool,
    min_size: int,
    depth: int,
    min_percent: float,
    limit: int,
    age_threshold: int,
    workers: int,
) -> None:
    path = path.resolve()
    console.print(f"[bold blue]Scanning[/] {path}...")
    console.print("[dim blue]Press Ctrl+C to break scanning at any time...\n")

    # Phase 0: Initialize Engine and Signatures
    sig_manager = SignatureManager()
    engine = HeuristicEngine(age_threshold_days=age_threshold)

    # Phase 1: Scan and build tree (Live Updates)
    from fsgc.rust_scanner import RustScanner
    scanner = RustScanner(path, signatures=sig_manager.signatures)

    async def run_scan() -> DirectoryNode | None:
        root_node = DirectoryNode(path=path)
        last_update_time = 0.0
        update_interval = 0.1  # 100ms (10Hz refresh)
        start_time = time.time()
        
        try:
            with Live(console=console, refresh_per_second=10) as live:
                async for data in scanner.scan():
                    # Parse snapshot or final result
                    if "status" in data:
                        # Snapshot
                        # root_node.confirmed_size = data["root_size"]
                        # ...
                        pass
                    elif "candidates" in data:
                        # Final Result
                        for candidate in data["candidates"]:
                            # Add candidate node to the tree
                            pass
                        root_node.is_fully_explored = True
                        break
                        
                    current_time = time.time()
                    if current_time - last_update_time >= update_interval:
                        # Update live tree
                        live.update(Text(f"Scanning... Scanned {data.get('scanned_count', 0)} items, Found {data.get('candidates_count', 0)} candidates, Current size: {format_size(data.get('root_size', 0))}"))
                        last_update_time = current_time
        except asyncio.CancelledError:
            console.print("\n[bold yellow]Scan interrupted. Proceeding to cleanup...[/]\n")

        if root_node.is_fully_explored:
            duration = time.time() - start_time
            console.print(
                f"\n[bold green]Scan finished in {duration:.2f}s "
            )
        
        return root_node

    try:
        root_node = asyncio.run(run_scan())
    except KeyboardInterrupt:
        return
    if not root_node:
        return

    console.print(f"\nTotal size: [bold]{format_size(root_node.size)}[/].")

    # Phase 3: Mark (Scoring)
    with console.status("[bold yellow]Aggregating heuristic scores...[/]"):
        # We need a way to get all scored nodes from the tree
        node_scores = engine.apply_scoring(root_node, sig_manager.signatures)

    # Phase 4: Aggregate (Grouping)
    groups = group_by_signature(node_scores)

    # Phase 5: Prompt (Interactive Selection)
    if not groups:
        console.print("\n[green]No garbage matching your signatures was found.[/]")
        return

    console.print("\n[bold yellow]Garbage Collection Proposal:[/]")
    selected_groups = prompt_for_deletion(groups)

    if not selected_groups:
        console.print("[yellow]No items selected. Aborting.[/]")
        return

    # Phase 6: Sweep (Final Action)
    action = "dry" if dry_run else prompt_confirm_action()

    if action == "abort":
        console.print("[red]Aborted.[/]")
    elif action == "dry":
        sweep(selected_groups, dry_run=True)
    elif action == "run":
        sweep(selected_groups, dry_run=False)


@app.command()
def scan(
    path: Annotated[Path, typer.Argument(help="Root path to start scanning from.")] = Path("."),
    dry_run: Annotated[
        bool, typer.Option("--dry-run", help="Show what would be collected without deleting.")
    ] = False,
    min_size: Annotated[
        int, typer.Option("--min-size", help="Minimum size in bytes to report.")
    ] = 0,
    depth: Annotated[int, typer.Option("--depth", "-d", help="Maximum display depth.")] = 2,
    min_percent: Annotated[
        float, typer.Option("--min-percent", "-p", help="Minimum size percentage of parent.")
    ] = 0.01,
    limit: Annotated[
        int, typer.Option("--limit", "-l", help="Maximum number of children to list individually.")
    ] = 10,
    age_threshold: Annotated[
        int, typer.Option("--age", "-a", help="Age threshold in days for recency heuristic.")
    ] = 90,
    workers: Annotated[
        int,
        typer.Option(
            "--workers",
            "-w",
            help="Number of concurrent workers.",
            show_default=f"dynamic [current: {DEFAULT_WORKERS}]",
        ),
    ] = DEFAULT_WORKERS,
) -> None:
    """
    Scans a directory for garbage and proposes collection.
    """
    _do_scan(path, dry_run, min_size, depth, min_percent, limit, age_threshold, workers)


def get_inspect_label(path: Path, trail: GCTrail) -> Text:
    label = Text()
    label.append(path.name if path.name else str(path), style="bold blue")
    label.append(" - ", style="dim")
    label.append(format_size(trail.total_size), style="green")
    dt = datetime.datetime.fromtimestamp(trail.timestamp, datetime.UTC)
    ts_str = dt.strftime("%Y-%m-%d %H:%M")
    label.append(f" ({ts_str})", style="dim")
    return label


def build_inspect_tree(path: Path, max_depth: int, current_depth: int = 1) -> Tree | None:
    trail_path = path if (path.is_file() and path.suffix == ".gctrail") else path / ".gctrail"
    if not trail_path.exists():
        return None

    try:
        data = trail_path.read_bytes()
        trail = GCTrail.from_bytes(data)
    except Exception:
        return None

    node_path = path if path.is_dir() else path.parent
    tree = Tree(get_inspect_label(node_path, trail))

    if current_depth < max_depth:
        for sub in trail.top_subdirs:
            subdir_path = node_path / sub.name
            if subdir_path.is_dir():
                sub_tree = build_inspect_tree(subdir_path, max_depth, current_depth + 1)
                if sub_tree:
                    tree.add(sub_tree)
                else:
                    leaf = Text()
                    leaf.append(sub.name, style="blue")
                    leaf.append(" - ", style="dim")
                    leaf.append(format_size(sub.size), style="dim green")
                    tree.add(leaf)
            else:
                leaf = Text()
                leaf.append(sub.name, style="dim blue")
                leaf.append(" - ", style="dim")
                leaf.append(format_size(sub.size), style="dim green")
                tree.add(leaf)
    return tree


@app.command(name="inspect")
def inspect(
    path: Annotated[Path, typer.Argument(help="Path to the directory containing .gctrail.")] = Path(
        "."
    ),
    depth: Annotated[
        int, typer.Option("--depth", "-d", help="Recursion depth for trail inspection.")
    ] = 1,
) -> None:
    """
    Inspect the contents of .gctrail files.
    """
    tree = build_inspect_tree(path, depth)
    if tree:
        console.print(tree)
    else:
        console.print(f"[red]Error:[/] No .gctrail found at {path}")
        raise typer.Exit(1)


def run() -> None:
    """
    Entry point for the CLI.
    """
    app()


if __name__ == "__main__":
    run()
