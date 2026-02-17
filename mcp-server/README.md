# Sentinel MCP Server

Exposes System Sentinel metrics as MCP tools for Claude Code integration.

## Tools

| Tool | Description |
|------|-------------|
| `get_sentinel_summary` | Current system health: memory, swap, load, top processes |
| `get_memory_timeline` | Memory history (up to 30 min) with ASCII visualization |
| `get_process_details` | Deep dive on a specific PID |

## Setup

```bash
cd mcp-server
uv venv && uv pip install mcp
```

## Registration

Add to `~/.claude.json` under `mcpServers`:

```json
"sentinel": {
  "command": "/path/to/system-sentinel/mcp-server/.venv/bin/python",
  "args": ["/path/to/system-sentinel/mcp-server/sentinel_mcp.py"]
}
```

## Requirements

- Sentinel daemon running (`/tmp/system-sentinel.soc` socket)
- Python 3.10+
- MCP library

## Architecture

```
┌─────────────────┐     Unix Socket     ┌──────────────────┐
│ Sentinel Daemon │ ──────────────────► │ Sentinel MCP     │
│ (Rust)          │  JSON metrics       │ Server (Python)  │
└─────────────────┘                     └────────┬─────────┘
                                                 │ stdio
                                                 ▼
                                        ┌──────────────────┐
                                        │ Claude Code      │
                                        └──────────────────┘
```

The MCP server maintains:
- Latest metrics snapshot (updated every 30s from daemon)
- Rolling 30-minute history for trend analysis
