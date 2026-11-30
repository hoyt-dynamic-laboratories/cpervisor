# cpervisor — Documentation

cpervisor is a lean agent harness for a running llama.cpp server.

A cpervisor-llama deployment is one operator-owned system with two configuration domains:

- **llama.cpp** owns inference runtime configuration: model/GGUF, context allocation, CPU/GPU placement, threads, parallelism, host, port, and other backend tuning.
- **cpervisor** owns harness configuration: which server/profile to use, API model identity, agent instructions, tools/web behavior, and UI behavior.

The two programs are configured separately but must agree on the server address and API model identity.

## 1. Start llama.cpp

Example local llama.cpp service:

```ini
[Service]
Type=exec
User=<user>
WorkingDirectory=/path/to/llama.cpp
ExecStart=/path/to/llama.cpp/build/bin/llama-server \
  -m /path/to/model.gguf \
  -c <context> \
  -t <threads> \
  -tb <batch-threads> \
  --parallel 1 \
  --host 127.0.0.1 \
  --port 8081 \
  --alias example-model
Restart=on-failure
RestartSec=10
```

CPU/GPU placement, thread counts, context size, and other inference tuning belong to llama.cpp and should be set for the host running the model.

The important cross-domain values are:

```text
llama --host + --port  <->  cpervisor endpoint
llama --alias          <->  cpervisor model
```

cpervisor does not manage the llama.cpp server lifecycle; exiting cpervisor leaves the server running.

Profile names, service names, and launcher names are operator-defined handles; they are not model identity.

## 2. Configure cpervisor

Example `cpervisor.toml`:

```toml
[ui]
cockpit = true

[agent]
instructions_file = "instructions.md"

[profiles.local]
endpoint = "http://127.0.0.1:8081/v1/chat/completions"
model = "example-model"

[web]
enabled = true

[web.search]
providers = ["brave", "bing", "google"]
```

### Permanent bare-terminal mode

To make bare-terminal mode the default on every launch, set the `[ui]` option to:

```toml
[ui]
cockpit = false
```

This starts cpervisor directly in bare-terminal mode and disables the cockpit's moving ticker redraws. F4 remains available to toggle cockpit/bare mode for the current session; the configured default applies again on the next launch.

## 3. Build and run

```sh
cargo build --release --locked
./target/release/cpervisor --profile local
```

Cargo regenerates `tools.generated.json` from the runtime tool definitions.

Interactive launches use the terminal's primary screen. F4 toggles cockpit/bare mode for the session. Passing a prompt on the command line uses the headless path.

## 4. Operating cpervisor

cpervisor is a single-agent, turn-based harness. One operator prompt initiates one turn. The turn may include multiple model requests and tool calls before returning control to the operator.

### Interactive controls

| Input | Function |
|---|---|
| Enter | Submit the prompt. |
| Ctrl-J | Insert a newline without submitting. |
| Esc | Interrupt the active turn. |
| F4 | Toggle cockpit/bare terminal mode. |
| Ctrl-C | Exit cpervisor. |
| `/help` | Display operating commands and controls. |
| `/status` | Display the active model and endpoint. |
| `/history [page]` | Read a page of the current session's history. |
| `/exit` | Exit cpervisor. |

These controls and slash commands are available only in interactive sessions.

Bracketed paste does not submit a prompt; press Enter to submit it. The terminal's scrollback is available for reviewing output.

### Turn execution

- Only one operator turn is active at a time.
- No mid-turn prompts or operator input to the model are supported. To change instructions during a turn, interrupt it with Esc and submit a new prompt when control returns.
- Model requests, tool execution, and subsequent model continuations belong to the same turn. A tool call is not a new operator turn.
- cpervisor does not provide sub-agents, agent delegation, or parallel agent execution.
- cpervisor does not provide background agent execution, scheduled turns, or unattended continuation between operator prompts.
- Interrupting a turn does not undo commands already executed, files already modified, or other completed tool actions.

## 5. Host dependencies

| Function | Required program |
|---|---|
| Read/write files | `cat` |
| List directories | `find` |
| Search files | `rg`, or `grep` if `rg` is unavailable |
| Run commands | `/bin/sh` |
| `curl` / `wget` tools | the named program |
| Fetch URLs | `curl`, or `wget`; `lynx` for HTML text extraction |
| Web search | `curl`, or `wget`; `python3` standard library |

Fallbacks are used only when the preferred program is missing, not when a request fails.

## 6. Current tool limits

```text
File read:        64 KiB, UTF-8
File write:       1 MiB
Directory list:   1,024 entries / 64 KiB
File search:      30 s / 64 KiB output
Shell:            30 s default / 300 s maximum
Shell capture:    512 KiB each stdout and stderr
Managed web:      30 s / 5 redirects / 2 MiB downloaded / 64 KiB returned
```

These are cpervisor harness limits, not llama.cpp inference limits.

## 7. Worked example: Nemotron-3 Super on a Dell R720 CPU server

The following is one known CPU-only deployment example. It is useful as a complete reference for how the llama.cpp and cpervisor sides fit together; it is not a universal performance recommendation.

### llama.cpp

```sh
/path/to/llama.cpp/build/bin/llama-server \
  -m /path/to/Nemotron-3-Super-120B-Q4_K.gguf \
  -ngl 0 \
  -c 262144 \
  -t 32 \
  -tb 32 \
  --parallel 1 \
  --host 127.0.0.1 \
  --port 8081 \
  --alias nemotron-3-super-120b-q4_k
```

This example runs inference on the CPU (`-ngl 0`) with 32 inference and batch threads, one parallel slot, and a 262144-token server context. Those values are specific to the host and model; change them to suit your own hardware and llama.cpp deployment.

### cpervisor

```toml
[profiles.nemo3]
endpoint = "http://127.0.0.1:8081/v1/chat/completions"
model = "nemotron-3-super-120b-q4_k"
```

Run it with:

```sh
./target/release/cpervisor --profile nemo3
```

The important relationship is unchanged:

```text
127.0.0.1:8081                 <->  cpervisor endpoint
nemotron-3-super-120b-q4_k      <->  cpervisor model
```

llama.cpp determines how the model is actually loaded and executed; cpervisor connects to that already-running server and identifies the model through the matching API alias.

## 8. Platform and terminal compatibility

cpervisor is developed and tested on GNU/Linux.

| Environment | Status |
|---|---|
| GNOME Terminal | Primary development and shakeout environment. |
| xterm | Operational, minor scrolling issues. |

Both cockpit and bare-terminal operation are supported. Terminal-specific rendering, keyboard handling and scrollback behavior may vary.

## 9. Known limitations

- Agent tools operate with the permissions of the operating-system user running cpervisor. The harness is not a security sandbox.
- Model behavior, tool-call reliability and inference performance depend on the selected model and llama.cpp configuration.
- HRS consumes model context as execution history accumulates.
- While this harness facilitates inference on older CPU-only machines, if you do not have enough system RAM to fully load the model weights, you will need NVMe to have any practical usability. The HDD bottleneck is undefeated.

## 10. Known bugs

### Incomplete generation handling

The provider does not currently validate the terminal `finish_reason` of a completed response. A generation terminated by the context or output limit may be reported as successful, and assembled tool calls may be dispatched despite the incomplete generation.

### Subprocess timeout cleanup

A subprocess that leaves detached descendants holding output pipes open may prevent cleanup from completing within the configured timeout.

### Session file permissions

The permissions of `hrs.json`, `cpervisor.log` and `cpervisor.raw.log` are not explicitly restricted by cpervisor. These files may contain sensitive operator data, commands, file contents and model responses.

### xterm scrollback

Scrolling not identical to gnome-terminal seamless performance, needs to be investigated.

### Configuration diagnostics

An invalid `ui.cockpit` boolean value may produce a diagnostic incorrectly referencing `web.enabled`. This affects the diagnostic message, not configuration parsing.

