# claud-chat-acp

`claud-chat` is a versatile CLI tool for interacting with Claude Code over the [Agent Client Protocol (ACP)](https://github.com/zed-industries/agent-client-protocol). It supports direct one-shot prompts, an interactive REPL, and a daemon mode for high-performance integrations via Unix sockets.

## Features

- **One-shot Mode**: Quickly send a prompt and get a response.
- **Interactive REPL**: Maintain a conversation with Claude in your terminal.
- **Daemon Mode**: Run a persistent session in the background to avoid startup overhead.
- **Flexible IO**: Supports stdin piping and JSON output for easy scripting.
- **Debugging**: Built-in JSON-RPC tracing.

## Installation

Ensure you have [Rust](https://www.rust-lang.org/) installed, then clone the repository and build:

```bash
cargo build --release
```

The binary will be available at `target/release/claud-chat`.

## Usage

### One-shot Prompt

Send a prompt directly:
```bash
claud-chat "Explain quantum entanglement in one sentence."
```

Or via stdin:
```bash
echo "Summarize this file" | claud-chat -
```

### Interactive REPL

Start a conversation:
```bash
claud-chat --repl
```

### Daemon Mode

To minimize the latency of starting a new Claude session for every request, you can run `claud-chat` as a daemon.

1. **Start the daemon**:
   ```bash
   claud-chat --daemon
   ```
   *By default, it listens on `/tmp/claud-chat-$USER.sock`.*

2. **Connect and send prompts**:
   ```bash
   claud-chat --connect "How's the weather in code-land?"
   ```

3. **Shutdown the daemon**:
   ```bash
   claud-chat --connect --shutdown
   ```

## Configuration & Options

- `--agent-cmd <CMD>`: Override the default agent command (default: `AcpAgent::zed_claude_code()`).
- `--model <MODEL>`: Set the model ID (e.g., `sonnet`, `haiku`, `opus`).
- `--json`: Output replies and metadata as a single JSON line.
- `--quiet, -q`: Suppress banners and prompts (useful for scripts).
- `--trace`: Print raw JSON-RPC traffic to stderr.
- `--socket <PATH>`: Specify a custom Unix socket path for daemon/client modes.

## Requirements

- A compatible ACP agent (defaults to the Zed-provided Claude Code wrapper).
- Unix-like environment (for Unix sockets in daemon mode).

## License

This project is licensed under the same terms as the `agent-client-protocol` (refer to the repository for details).
