# pawgrep

pawgrep finds code for coding agents. You describe what you are looking for, and it returns the few places worth reading, with line ranges. It has no embeddings, no model and no background indexing, so it works on the first call in a fresh clone or worktree.

```console
$ pawgrep listen together host transfer to another participant
shared/src/commonMain/kotlin/com/metrolist/shared/ui/listentogether/ListenTogetherScreen.kt:1655-1677 ListenTogetherRoomScreen
  1655: SectionTitle(stringResource(Res.string.listen_together_participants))
shared/src/commonMain/kotlin/com/metrolist/shared/listentogether/ListenTogetherManager.kt:682-709 transferHost
  706: if (_role.value != ListenTogetherRoomRole.HOST || userId == _userId.value) return
docs/listen-together.md:38-66
  38: The new host loads the room track and syncs playback even when paused. A transfer keeps the current position.
...
$ pawgrep def ListenTogetherManager.transferHost
```

## Install

Linux only. Download a binary from the [releases page](https://github.com/nyxiereal/pawgrep/releases) into `~/.local/bin`, or build it with Rust 1.88 or newer:

```sh
cargo install --git https://github.com/nyxiereal/pawgrep
pawgrep setup    # installs and starts the systemd user socket
```

Then add one stdio MCP server to each agent:

```sh
claude mcp add -s user pawgrep -- pawgrep mcp
codex mcp add pawgrep -- pawgrep mcp
```

Cursor (`~/.cursor/mcp.json`) and Antigravity (`~/.gemini/config/mcp_config.json`) take JSON:

```json
{ "mcpServers": { "pawgrep": { "command": "pawgrep", "args": ["mcp"] } } }
```

## Tools

- `search(query, root?, limit?)` returns up to five ranked places by default.
- `definition(symbol, root?)` prints the source of a function, type or constant. It accepts `name` or `Owner.name`.

`root` defaults to the directory the agent runs in. Both tool definitions together are about 900 characters. For exact strings, `rg` is still the right tool.

## How it works

`search` reads every text file that `.gitignore` allows. It skips hidden files such as `.env`, except CI folders like `.github`. It splits identifiers such as `DefaultStreamResolver` into words and reduces words to a stem so that `resolving` matches `resolver`. It ranks files with BM25 plus file name matches, then picks the best 30-line window in each leading file.

`definition` recognises definitions by the shape of the line, not with a parser per language. It handles common languages and can miss unusual syntax.

Each agent runs `pawgrep mcp`, a relay that uses about 4 MB of RAM. All searches run in one daemon that systemd starts on the first call. The daemon exits after five idle minutes, runs two searches at a time, and is limited to 256 MB of RAM and low CPU and disk priority. Without the daemon, the relay searches by itself.

pawgrep refuses to search `/`, your home directory, or a directory that is or contains a mount point. A Git repository is always allowed, even when it is a mount point itself, but anything mounted inside it is skipped.

## Huge trees

A live scan stops after ten seconds. For trees such as AOSP, build a small index first:

```sh
pawgrep index ~/android          # build, or refresh what changed
pawgrep index --full ~/android   # rebuild from nothing
pawgrep index --drop ~/android   # delete
```

The index lives in `~/.local/share/pawgrep` and records which files contain which words, and which names each file defines. pawgrep still reads the files themselves to rank and print results, so it never shows old text, but files added since the last refresh are missing. Trees under 20,000 files are always scanned live, even when an index exists.

pawgrep skips source files over 16 MB and data files, such as JSON and XML, over 1 MB.

## Measurements

These compare pawgrep 0.1.0 with zvec-grep 0.3.1 (Potion Code embeddings, hybrid search) on one desktop with a Ryzen CPU and an NVMe drive. The large tree is an Android 17 checkout.

| Android tree | pawgrep | zvec-grep |
|---|---:|---:|
| Files indexed | 1,878,336 | 749,063 |
| Written during a full build | 1.25 GB | 1,584 GB |
| Peak RAM during a full build | 167 MB | not measured |
| Index size | 0.61 GB | 106 GB |

For ranking, each query is the subject of a real commit, and a hit means that a file changed by that commit is in the top five.

| Top-five hit rate | Queries | pawgrep | zvec-grep |
|---|---:|---:|---:|
| Four repositories used to check parameters | 280 | 0.75 | 0.62 |
| Six other repositories | 279 | 0.75 | 0.68 |
| Android tree | 54 | 0.48 | 0.33 |

pawgrep matches words, not meaning. If the query and the code share no words, it finds nothing useful.

## License

MIT
