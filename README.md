# pawgrep

pawgrep finds code for coding agents. You describe what you are looking for, and it returns the few places worth reading, with line ranges. It has no embeddings, no model and no background indexing, so it works on the first call in a fresh clone or worktree.

```console
$ pawgrep sleep timer fade out
shared/src/commonMain/kotlin/com/metrolist/shared/playback/SleepTimerController.kt:245-255 private fun updateFade(remainingMs: Long?)
desktopApp/src/jvmMain/kotlin/com/metrolist/desktop/ui/components/Player.kt:219-240 internal fun SleepTimerDialog(onDismiss: () -> Unit)
desktopApp/src/jvmMain/kotlin/com/metrolist/desktop/state/playback/DesktopPlaybackController.kt:120-127 private fun sleepTimerState() =
...
$ pawgrep def SleepTimerController.updateFade
shared/src/commonMain/kotlin/com/metrolist/shared/playback/SleepTimerController.kt:245-255
    private fun updateFade(remainingMs: Long?) {
        if (fadeDurationMs == null && remainingMs != null) fadeDurationMs = remainingMs.coerceIn(1L, FADE_DURATION_MS)
        val fadeDuration = fadeDurationMs ?: FADE_DURATION_MS
        val gain =
            if (_state.value.fadeOut && remainingMs != null && remainingMs <= fadeDuration) {
                remainingMs.toFloat() / fadeDuration
            } else {
                1f
            }
        applyGain(gain)
    }
```

## Install

Linux only. Download a binary from the [releases page](https://github.com/nyxiereal/pawgrep/releases) into `~/.local/bin`, or build it with Rust 1.88 or newer. After 0.1.1, the binaries need glibc 2.35 or newer, which Ubuntu 22.04 and Debian 12 have. On older systems and on Alpine, build it yourself.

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

- `search(query, root?, limit?)` returns up to eight ranked places by default.
- `definition(symbol, root?)` prints the source of a function, type or constant. It accepts `name` or `Owner.name`. When several definitions fit equally well, it shows up to three and lists more with their owners, so it never guesses.

`root` defaults to the directory the agent runs in. Both tool definitions together are about 900 characters. For exact strings, `rg` is still the right tool.

## How it works

`search` reads every text file that `.gitignore` allows. It skips hidden files such as `.env`, except CI folders like `.github`. It splits identifiers such as `DefaultStreamResolver` into words and reduces words to a stem so that `resolving` matches `resolver`. It ranks files with BM25 plus file name matches, then looks for the functions in the leading files whose names and bodies match best. It returns up to three places per file.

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

### Compared with 0.1.1

Median time of one command with the files already in RAM, on a desktop with a Ryzen CPU. Both versions are glibc builds. Metrolist and GmsCore are scanned live, and the Android tree uses its index.

| Query | Tree | 0.1.1 | Now |
|---|---|---:|---:|
| `sleep timer fade out` | Metrolist | 11.9 ms | 10.5 ms |
| `def SleepTimer` | Metrolist | 8.4 ms | 7.8 ms |
| `resolve sign in account` | GmsCore | 12.2 ms | 11.5 ms |
| `camera session capture request` | Android | 21.3 ms | 14.9 ms |
| `ActivityManagerService` | Android | 27.2 ms | 17.9 ms |
| `def get` | Android | 816 ms | 78 ms |

Peak RAM for `def get` fell from 162 MB to 47 MB. A full index build of a generated tree with 31,170 files writes 7.7 MB, down from 14.0 MB. A refresh that finds no changes writes no index data.

### Compared with zvec-grep

These were measured with pawgrep 0.1 and have not been repeated since. They compare it with zvec-grep 0.3.1 (Potion Code embeddings, hybrid search) on one desktop with a Ryzen CPU and an NVMe drive. The large tree is an Android 17 checkout.

| Android tree | pawgrep | zvec-grep |
|---|---:|---:|
| Files indexed | 1,878,336 | 749,063 |
| Written during a full build | 1.39 GB | 1,584 GB |
| Peak RAM during a full build | 179 MB | not measured |
| Index size | 0.67 GB | 106 GB |

For ranking, each query is the subject of a real commit, and a hit means that a file changed by that commit is in the top five.

| Top-five hit rate | Queries | pawgrep | zvec-grep |
|---|---:|---:|---:|
| Four repositories used to check parameters | 280 | 0.77 | 0.62 |
| Six other repositories | 279 | 0.75 | 0.68 |
| Android tree | 54 | 0.44 | 0.33 |

The second test is closer to how agents ask. The query is the first sentence of a function's doc comment, the comments are removed from the code, and the answer is that function. It has 246 queries over four repositories.

| Plain-language questions | pawgrep | zvec-grep |
|---|---:|---:|
| Right file in the top five | 0.61 | 0.57 |
| Right function inside one of the top five places | 0.39 | 0.43 |
| Average lines per place | 23 | 236 |
| Characters returned for ten results | 1,332 | 6,564 |

pawgrep matches words, not meaning. If the query and the code share no words, it finds nothing useful, and a tool with embeddings can do better there.

## License

MIT
