#!/usr/bin/env python3
"""
System Sentinel MCP Server

Exposes Sentinel metrics as MCP tools for Claude Code integration.
Connects to Sentinel daemon via Unix socket to retrieve real-time system data.
"""

import asyncio
import json
import sys
from collections import deque
from typing import Optional

# MCP imports
from mcp.server import Server
from mcp.server.stdio import stdio_server
from mcp.types import TextContent, Tool

SOCKET_PATH = "/tmp/system-sentinel.soc"
MAX_HISTORY = 60  # 30 minutes at 30s intervals

# Global state
latest_metrics: Optional[dict] = None
metrics_history: deque = deque(maxlen=MAX_HISTORY)
server = Server("sentinel-mcp")


async def connect_to_daemon():
    """Connect to Sentinel daemon and continuously read metrics."""
    global latest_metrics

    while True:
        try:
            reader, _writer = await asyncio.open_unix_connection(SOCKET_PATH)
            print(f"Connected to Sentinel daemon at {SOCKET_PATH}", file=sys.stderr)

            while True:
                line = await reader.readline()
                if not line:
                    break
                try:
                    metrics = json.loads(line.decode())
                    latest_metrics = metrics
                    metrics_history.append({
                        "timestamp": metrics.get("timestamp"),
                        "memory_percent": metrics.get("memory_percent"),
                        "swap_percent": metrics.get("swap_percent"),
                        "memory_used": metrics.get("memory_used"),
                        "load_1m": metrics.get("load_1m"),
                    })
                except json.JSONDecodeError:
                    pass

        except (ConnectionRefusedError, FileNotFoundError):
            print(f"Sentinel daemon not available at {SOCKET_PATH}, retrying...", file=sys.stderr)
        except Exception as e:
            print(f"Connection error: {e}", file=sys.stderr)

        await asyncio.sleep(5)


def format_bytes(b: int | float) -> str:
    """Format bytes as human-readable string."""
    bf = float(b)
    for unit in ["B", "KB", "MB", "GB", "TB"]:
        if abs(bf) < 1024:
            return f"{bf:.1f} {unit}"
        bf /= 1024
    return f"{bf:.1f} PB"


@server.list_tools()
async def list_tools():
    """List available Sentinel tools."""
    return [
        Tool(
            name="get_sentinel_summary",
            description="Get current system health summary: memory/swap usage, load, top processes, and recent alerts. Use this to understand the current state of the system.",
            inputSchema={
                "type": "object",
                "properties": {},
                "required": [],
            },
        ),
        Tool(
            name="get_memory_timeline",
            description="Get memory usage history over the last 30 minutes for trend analysis. Returns timestamped memory percentages to identify growth patterns or leaks.",
            inputSchema={
                "type": "object",
                "properties": {
                    "minutes": {
                        "type": "integer",
                        "description": "Number of minutes of history to retrieve (max 30)",
                        "default": 10,
                    }
                },
                "required": [],
            },
        ),
        Tool(
            name="get_process_details",
            description="Get detailed information about a specific process by PID: memory usage, CPU, executable path. Use to investigate suspicious or memory-hungry processes.",
            inputSchema={
                "type": "object",
                "properties": {
                    "pid": {
                        "type": "integer",
                        "description": "Process ID to look up",
                    }
                },
                "required": ["pid"],
            },
        ),
        Tool(
            name="get_neural_engine_status",
            description="Get Apple Silicon power and thermal metrics including CPU, GPU, and Neural Engine (ANE) power consumption, plus thermal pressure state. Useful for monitoring ML workloads and system thermals.",
            inputSchema={
                "type": "object",
                "properties": {},
                "required": [],
            },
        ),
    ]


@server.call_tool()
async def call_tool(name: str, arguments: dict):
    """Handle tool calls."""

    if name == "get_sentinel_summary":
        if not latest_metrics:
            return [TextContent(
                type="text",
                text="Sentinel daemon not connected. Start the daemon with: system-sentinel"
            )]

        m = latest_metrics

        # Determine health state
        health = "🟢 Healthy"
        if m["memory_percent"] > 90 or (m["swap_percent"] > 50 and m["memory_percent"] > 80):
            health = "🔴 Critical"
        elif m["memory_percent"] > 80 or m["swap_percent"] > 30:
            health = "🟡 Warning"

        # Format top processes
        top_procs = []
        for p in m.get("top_processes", [])[:5]:
            name_display = p.get("name", "unknown")
            mem_mb = p.get("memory_mb", 0)
            cpu = p.get("cpu_usage", 0)
            pid = p.get("pid", 0)
            top_procs.append(f"  • {name_display} (PID {pid}): {mem_mb:.0f} MB, {cpu:.1f}% CPU")

        # Format aggregated processes if available
        agg_procs = []
        for p in m.get("aggregated_processes", [])[:5]:
            name_display = p.get("name", "unknown")
            mem_mb = p.get("memory_mb", 0)
            agg_procs.append(f"  • {name_display}: {mem_mb:.0f} MB")

        growth_rate = m.get("memory_growth_rate")
        growth_str = f"{growth_rate:.2f} GB/hr" if growth_rate else "N/A"

        summary = f"""System Sentinel Status: {health}

**Memory**
  Used: {format_bytes(m['memory_used'])} / {format_bytes(m['memory_total'])} ({m['memory_percent']:.1f}%)
  Growth Rate: {growth_str}

**Swap**
  Used: {format_bytes(m['swap_used'])} / {format_bytes(m['swap_total'])} ({m['swap_percent']:.1f}%)

**Load Average**
  1m: {m['load_1m']:.2f} | 5m: {m['load_5m']:.2f} | 15m: {m['load_15m']:.2f}

**Top Processes by Memory**
{chr(10).join(top_procs) if top_procs else "  No data"}
"""

        if agg_procs:
            summary += f"""
**App Groups (Aggregated)**
{chr(10).join(agg_procs)}
"""

        return [TextContent(type="text", text=summary)]

    elif name == "get_memory_timeline":
        minutes = arguments.get("minutes", 10)
        minutes = min(minutes, 30)  # Cap at 30 minutes

        if not metrics_history:
            return [TextContent(
                type="text",
                text="No historical data available yet. Wait for the daemon to collect metrics."
            )]

        # Calculate how many entries to show (30s intervals)
        entries_needed = minutes * 2
        history = list(metrics_history)[-entries_needed:]

        if not history:
            return [TextContent(type="text", text="No data in the requested time range.")]

        # Format timeline
        lines = [f"Memory Timeline (last {minutes} minutes):\n"]
        for entry in history:
            ts = entry.get("timestamp", "?")
            mem_pct = entry.get("memory_percent", 0)
            swap_pct = entry.get("swap_percent", 0)
            load = entry.get("load_1m", 0)

            # Simple bar visualization
            bar_len = int(mem_pct / 5)  # 20 chars max
            bar = "█" * bar_len + "░" * (20 - bar_len)

            lines.append(f"  {ts}: [{bar}] {mem_pct:.1f}% (swap: {swap_pct:.1f}%, load: {load:.1f})")

        # Calculate trend
        if len(history) >= 2:
            first_mem = history[0].get("memory_percent", 0)
            last_mem = history[-1].get("memory_percent", 0)
            trend = last_mem - first_mem
            trend_str = f"+{trend:.1f}%" if trend > 0 else f"{trend:.1f}%"
            lines.append(f"\nTrend: {trend_str} over {minutes} minutes")

        return [TextContent(type="text", text="\n".join(lines))]

    elif name == "get_process_details":
        pid = arguments.get("pid")
        if not pid:
            return [TextContent(type="text", text="Error: PID is required")]

        if not latest_metrics:
            return [TextContent(type="text", text="Sentinel daemon not connected.")]

        # Search in top_processes
        for p in latest_metrics.get("top_processes", []):
            if p.get("pid") == pid:
                details = f"""Process Details (PID {pid})

**Name**: {p.get('name', 'unknown')}
**Memory**: {p.get('memory_mb', 0):.1f} MB ({format_bytes(p.get('memory_bytes', 0))})
**CPU Usage**: {p.get('cpu_usage', 0):.1f}%
**Parent PID**: {p.get('parent_pid', 'N/A')}
**Executable**: {p.get('exe', 'N/A')}
"""
                return [TextContent(type="text", text=details)]

        # Search in aggregated_processes
        for p in latest_metrics.get("aggregated_processes", []):
            if p.get("pid") == pid or pid == 0:
                details = f"""Process Group Details

**Name**: {p.get('name', 'unknown')}
**Total Memory**: {p.get('memory_mb', 0):.1f} MB
**Total CPU**: {p.get('cpu_usage', 0):.1f}%

Note: This is an aggregated group, not a single process.
"""
                return [TextContent(type="text", text=details)]

        return [TextContent(
            type="text",
            text=f"Process with PID {pid} not found in current top processes. It may have exited or be using minimal resources."
        )]

    elif name == "get_neural_engine_status":
        if not latest_metrics:
            return [TextContent(
                type="text",
                text="Sentinel daemon not connected. Start the daemon with: system-sentinel"
            )]

        power = latest_metrics.get("power_metrics")
        if not power:
            return [TextContent(
                type="text",
                text="Power metrics not available. This requires macOS on Apple Silicon."
            )]

        # Map thermal pressure to emoji
        thermal_emoji = {
            "nominal": "🟢",
            "moderate": "🟡",
            "heavy": "🟠",
            "critical": "🔴",
        }.get(power.get("thermal_pressure", "nominal"), "⚪")

        status = f"""Apple Silicon Power & Thermal Status

**Thermal Pressure**: {thermal_emoji} {power.get('thermal_pressure', 'unknown').title()}

**Power Consumption**
  CPU: {power.get('cpu_power_watts', 0):.1f} W
  GPU: {power.get('gpu_power_watts', 0):.1f} W
  Neural Engine (ANE): {power.get('ane_power_watts', 0):.1f} W
  Package Total: {power.get('package_power_watts', 0):.1f} W

Note: Power values require IOReport API implementation (TODO).
Currently showing thermal state from pmset -g therm.
"""
        return [TextContent(type="text", text=status)]

    return [TextContent(type="text", text=f"Unknown tool: {name}")]


async def main():
    """Run the MCP server with daemon connection."""
    # Start daemon connection in background
    asyncio.create_task(connect_to_daemon())

    # Run MCP server
    async with stdio_server() as (read_stream, write_stream):
        await server.run(read_stream, write_stream, server.create_initialization_options())


if __name__ == "__main__":
    asyncio.run(main())
