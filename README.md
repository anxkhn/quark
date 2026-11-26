<p align="center">
  <img src="assets/banner.svg" alt="Quark" width="100%" />
</p>

# Quark

A coding agent with its own GPU-drawn desktop window, written in Rust on [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui), the framework Zed is built on, and inspired by [pi](https://github.com/earendil-works/pi). It ships as one 32 MB binary, idles at 134 MB of memory, and the whole agent core is under 1,400 lines you can read in one sitting.

> [!TIP]
> Website, docs, and install guide: **[labs.anaskhan.me/quark](https://labs.anaskhan.me/quark)**

![A thread where Quark reads a file and edits it](assets/screenshots/01-thread.png)

## What it does

**Signs in with what you already use.** If you've signed in with pi or OpenCode, Quark picks that up and you don't sign in again. An OpenAI API key, any OpenAI-compatible endpoint, or OpenRouter work too.

**Reads, edits, and runs things in your project.** The agent has seven tools: `read`, `write`, `edit`, `bash`, `grep`, `find`, and `ls`. Edits show up as a colored diff in the thread, so you see exactly what changed.

**Keeps every thread as a tree.** Sessions are JSONL v3 files modeled on pi's format, saved where pi keeps its own. Jump back to any earlier message and continue from there, and the old branch stays intact.

**Lets you pick context and effort per model.** Most models come with a short and a long context window. The picker shows both, plus the reasoning levels that model actually supports.

**Runs without the window too.** `--print` answers once and exits. `--mode json` streams one event per line. `--mode rpc` takes commands on stdin. Use them in scripts or wire Quark into other tools.

**Stays out of the way.** Shell commands run inline with `!`, slash commands open with `/`, and the actions you use most have keyboard shortcuts.

![Model picker with short and long context and effort levels](assets/screenshots/02-picker.png)

## Install

```sh
cargo install --git https://github.com/anxkhn/quark --locked
quark
```

Your system may need a few build tools first. The [install guide](https://labs.anaskhan.me/quark/docs/install/) detects your platform and shows just the steps you need.

Having a coding agent install it for you? Point it at [docs/agents.md](docs/agents.md). It's written for agents, with a check after every step and clear points to stop and ask.

## Use it

```sh
quark                                  # open the app in this folder
quark -c                               # continue the last thread
quark --context long --thinking high   # long context, more reasoning
quark -p "summarize src/"              # print the answer and exit
quark --mode json "list the files"     # one JSON event per line
```

| | |
| --- | --- |
| <kbd>Ctrl</kbd> <kbd>K</kbd> | Model, context, and effort |
| <kbd>Ctrl</kbd> <kbd>W</kbd> | Short or long context |
| <kbd>Ctrl</kbd> <kbd>T</kbd> | Next effort level |
| <kbd>Ctrl</kbd> <kbd>N</kbd> | New thread |
| <kbd>Ctrl</kbd> <kbd>B</kbd> | Show or hide the sidebar |
| <kbd>Ctrl</kbd> <kbd>O</kbd> | Collapse tool output |
| <kbd>Esc</kbd> | Close a dialog or stop the reply |

On macOS, <kbd>Cmd</kbd> works wherever <kbd>Ctrl</kbd> is listed. Everything else is in the [full reference](https://labs.anaskhan.me/quark/docs/).

## More screenshots

![Empty thread with starter prompts](assets/screenshots/03-new-thread.png)

![Light theme](assets/screenshots/04-light.png)

![Branch navigator for a thread](assets/screenshots/05-branches.png)

![Keyboard shortcuts](assets/screenshots/06-shortcuts.png)

![Settings in the light theme](assets/screenshots/07-settings.png)

## How it's built

The whole codebase is eight files. You can read the architecture in five minutes.

```mermaid
flowchart LR
    main --> cli
    main --> ui
    cli --> agent
    ui --> agent
    agent --> auth
    agent --> tools
    agent --> session
    ui --> session
```

A prompt goes from the window (or the command line) to `agent`. `agent` streams the model's reply, runs whatever tools it asks for, sends the results back, and repeats until the model is done. Every message lands in `session` as one line of JSONL.

**Core: 1,337 lines.** This is the whole coding agent: models, tools, sessions, and the command line. Counts leave out tests.

| File | Lines | Job |
| --- | ---: | --- |
| [`agent.rs`](src/agent.rs) | 230 | Streams replies and runs the tool loop |
| [`auth.rs`](src/auth.rs) | 237 | Sign-in, the model list, context tiers |
| [`tools.rs`](src/tools.rs) | 278 | The seven tools |
| [`session.rs`](src/session.rs) | 338 | Thread files, branches, HTML export |
| [`cli.rs`](src/cli.rs) | 201 | Flags and the print, JSON, and RPC modes |
| [`main.rs`](src/main.rs) | 53 | Starts a headless mode or the window |

**Interface: 2,461 lines.** The window, drawn with GPUI.

| File | Lines | Job |
| --- | ---: | --- |
| [`ui.rs`](src/ui.rs) | 2,329 | Sidebar, thread, composer, picker, dialogs |
| [`theme.rs`](src/theme.rs) | 132 | Dark and light colors |

The interface will grow as the app gets more polished. The core is meant to stay about this size. A coding agent doesn't need much code, and a good interface is worth spending lines on.

## Footprint

Measured on one Linux machine (4 cores, 32 GB). Idle memory is the whole process tree, 8 seconds after launch with nothing sent, middle of 3 runs.

| | Kind | Install size | Idle memory |
| --- | --- | ---: | ---: |
| Quark 0.2.0 | Desktop app | 32 MB | 134 MB |
| Codex 0.172.0 | Terminal app | 449 MB | 141 MB |
| OpenCode 2.3.2 | Terminal app | 1,016 MB | 178 MB |
| T3 Code 0.1.12 | Web and desktop app | 508 MB | not measured |

The test machine has no GPU, so Quark drew its window in software, which uses more memory than a real GPU would. Codex and OpenCode run inside a terminal whose own memory isn't counted. T3 Code's only instance on the machine was busy, so it wasn't measured idle. To repeat the measurement, run [`docs/bench.sh`](docs/bench.sh).

## Credits

Inspired by [pi](https://github.com/earendil-works/pi) by Earendil. Built on [GPUI](https://github.com/zed-industries/zed) by Zed Industries. Everything else Quark uses, and its licence, is listed in [docs/sources.md](docs/sources.md).

## License

[GPL-3.0-or-later](LICENSE)
