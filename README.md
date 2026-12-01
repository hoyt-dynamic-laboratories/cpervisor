
# cpervisor
- is a lightweight harness written in rust targeting CPU servers local or remote
- is model agnostic
- currently ships with a llama adapter


```text
   ______ ____  ___________    ___________ ____  ____
  / ____// __ \/ ____/ __ \ |  / /  _/ ___// __ \/ __ \
 / /    / /_/ / __/ / /_/ / | / // / \__ \/ / / / /_/ /
/ /___ / ____/ /___/ _, _/| |/ // / ___/ / /_/ / _, _/
\____//_/   /_____/_/ |_| |___/___//____/\____/_/ |_|
cpervisor

inference for the rest of us 
|/-\|\-/|/-\|\-/|
```
Version 0.3.14 - Never Fail Silently

## What is cpervisor?
cpervisor was born out of the need for a very lightweight harness because all I had was a Dell PowerEdge R720 server with two 8 core Xeon CPUs and way too much RAM for anything else. It was purchased back in the day to solve PIO Solver trees, which needed lots of RAM like LLMs.

OpenCode was tested but it was too slow to be practically used (on my CPU only server). I have always been a fan of Codex, it is written very performantly in rust and runs natively, however even it had extra features that amounted to more system overhead.

I needed something that talked to llama and gave the model tools to interact with its world. During my search I realized this did not seem to exist, because more is always better. So cpervisor was born, and naturally written in rust, because harnessing rogue agents is difficult enough without having to contend with an army of C memory daemons.

Simplify and add lightness; a core design principle for all low hp hardware.

## Accessibility as a core feature
cpervisor is about democratization of access to inference. I have run 500B-parameter models on a machine with only CPU and 96 GB of system RAM, not VRAM, and while it is slow, it is usable. So with democratization of access being a central objective, accessibility must naturally be a first-class feature.

During development of cpervisor, I somehow veered onto accessibility concerns that some users may have. While researching how to make software accessible, I found one of the main requests in more mature projects was bare terminal mode, reduction of spinny fidgets like predator ticker, and reduction or elimination of screen redraws.

I also realized that I was wasting precious compute on making the TUI pretty while the main objective was always to be as imperceptible to the system as possible; just provide an agent interface between the user and the llama model, and get the heck out of the way.

So F4 mode was developed as my humble attempt to write more accessible software and squeeze every last token/s out of my server. Pressing F4 switches between the cockpit and bare-terminal operation, removing live metrics, the predator ticker, and cockpit redraws. The terminal takes ownership of the transcript and scrollback. Performance metrics are still printed at the end of each turn, and F4 can bring the cockpit back whenever real-time metrics are useful.

Bare-terminal mode can also be made the default in cpervisor.toml by setting [ui] cockpit to false. That's it. No ASCII, no cockpit redraws, no spinning fidgets.

## The cockpit
The cockpit displays system time, a run clock that counts how long the last turn took, real-time and average token-generation rates, and a little ticker called "the predator ticker" to let you know system has not hung. In F4 mode the ticker gives way to `COLLATING` and the terminal handles the transcript. After a successful turn, the terminal prints `READY FOR INQUIRY`.

## Agent tools
An agent is just a chatbot if it doesn't have tools. But the tools were kept intentionally limited in count but broad in scope. This reduces resource overhead while still allowing the model to be capable of performing effectively all tasks.

Tools:
```text
read_file
list_dir
grep
write_file
shell
curl
wget
fetch_url
web_search
```

## Harness ROM Stream
Agent continuity is often treated as a summarization problem. The Harness ROM Stream treats it as a serialization problem.

HRS grew out of automotive ROM reverse-engineering work, where an agent operating against real files and tools repeatedly lost useful execution state between turns. `hrs.json` solved that problem by preserving each prompt, tool call, tool result, and model reply as an ordered JSON record. The harness carries that stream into the next turn, allowing the agent to continue from the recorded state instead of reconstructing its work from scratch.

JSON is the mechanism, not incidental packaging. It preserves the structure and order of execution while remaining portable, human-readable, and directly machine-loadable. A malformed or truncated stream fails as data rather than surviving as plausible prose.

The ROM in the name is literal at the agent boundary: the harness appends the record; the agent receives it as read-only memory. HRS preserves the actual execution, not a hallucinated account of what the agent thinks it did last turn.

## Documentation
- [Build, configuration and operating instructions](DOCUMENTATION.md)
- [Platform and terminal compatibility](DOCUMENTATION.md#8-platform-and-terminal-compatibility)
- [Known limitations](DOCUMENTATION.md#9-known-limitations)
- [Known bugs](DOCUMENTATION.md#10-known-bugs)
- [Development history](CHANGELOG.md)
- [Planned engineering work](TODO.md)

## License
cpervisor is free software distributed under the GNU General Public License, version 2. See [LICENSE](LICENSE.md).

Third-party dependency licenses and copyright notices are documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).


## cpervisor
There are many ways to put an agent around a language model.

Many of them arrive with a framework, a service stack, a database, a browser runtime, an event system, several abstraction layers, and an implicit demand for serious horsepower.

cpervisor takes the opposite position.
The harness is not the attraction.

cpervisor
inference for the rest of us

Copyright (C) 2026 Hoyt Dynamic Laboratories
