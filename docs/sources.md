# Sources

What Quark is built on, and the licence each piece comes with.

## Inspiration

| Project | Author | License | What Quark takes from it |
| --- | --- | --- | --- |
| [pi](https://github.com/earendil-works/pi) | Earendil | MIT | The tool set, the JSONL v3 session format, and the `~/.pi/agent` file layout |

## Framework

| Project | Author | License | Used for |
| --- | --- | --- | --- |
| [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui) | Zed Industries | Apache-2.0 | Drawing the window, layout, text, and input |

## Fonts

| Font | Author | License | Used for |
| --- | --- | --- | --- |
| [Google Sans Flex](https://github.com/google/fonts/tree/main/ofl/googlesansflex) | Google LLC | SIL OFL 1.1 | Interface text |
| [Intel One Mono](https://github.com/intel/intel-one-mono) | The Intel One Mono Project Authors | SIL OFL 1.1 | Code, diffs, and tool output |

Both fonts ship unmodified in `assets/fonts/`. Each file carries its copyright and licence notice in its metadata, which the OFL accepts in place of a separate text file.

## Rust crates

| Crate | License |
| --- | --- |
| [anyhow](https://github.com/dtolnay/anyhow) | MIT or Apache-2.0 |
| [chrono](https://github.com/chronotope/chrono) | MIT or Apache-2.0 |
| [clap](https://github.com/clap-rs/clap) | MIT or Apache-2.0 |
| [futures](https://github.com/rust-lang/futures-rs) | MIT or Apache-2.0 |
| [globset, ignore](https://github.com/BurntSushi/ripgrep) | Unlicense or MIT |
| [gpui, gpui_platform](https://github.com/zed-industries/zed) | Apache-2.0 |
| [regex](https://github.com/rust-lang/regex) | MIT or Apache-2.0 |
| [reqwest](https://github.com/seanmonstar/reqwest) | MIT or Apache-2.0 |
| [serde, serde_json](https://github.com/serde-rs) | MIT or Apache-2.0 |
| [similar](https://github.com/mitsuhiko/similar) | Apache-2.0 |
| [tokio](https://github.com/tokio-rs/tokio) | MIT |
| [uuid](https://github.com/uuid-rs/uuid) | MIT or Apache-2.0 |

These are Quark's direct dependencies. `cargo metadata` lists the full tree with licences.
