# Command Line

`waydriver` drives an app from a shell. Each command does one thing, so a test is an ordinary script with loops, conditions and variables, and an AI agent that can use a shell needs nothing else.

```sh
export WAYDRIVER_SESSION=$(waydriver session start gnome-calculator)

for key in 5 + 3 =; do
  waydriver click "//Button[@name='$key']"
done
waydriver screenshot -o result.png

waydriver session close
```

`waydriver --help` lists the commands, and `waydriver <command> --help` explains one.

## Install

With Nix, which brings mutter and everything else a session needs:

```sh
nix run github:BohdanTkachenko/waydriver#cli -- --help
```

Otherwise install the [runtime dependencies](../getting-started.md#runtime-dependencies) and build it from a checkout with `cargo install --path crates/waydriver-cli`.

## Sessions

`waydriver session start COMMAND [ARGS...]` starts the app in an invisible desktop of its own and prints the session's id once the app can be driven. Commands find the session through `WAYDRIVER_SESSION` or `--session`.

The app gets its own compositor, D-Bus session bus and settings, and its state, data and cache go to a directory that is deleted at the end. It doesn't see the copy of itself you may have open on your desktop, and it can't open a window there. This is not a security sandbox: the app can still read and write your files.

A session lasts until the app exits or until `waydriver session close`. It isn't closed for being idle, so a script may wait for days. If you would rather have forgotten sessions clean themselves up, start them with `--idle-timeout 30m`. A command that is still waiting counts as use.

Give the app's command in the foreground: a script that starts the app in the background and returns ends the session.

| Command | Purpose |
| --- | --- |
| `session start` | Start an app. Options include `--video`, `--resolution`, `--scale`, `--env`, `--setting`, `--cwd` and `--idle-timeout` |
| `session list` | Running sessions; with `--all`, also ended ones that still have a directory |
| `session show` | Everything known about a session as JSON, including how its app exited |
| `session dir` | The session's directory |
| `session close` | Close a session, or `--all` of them. The directory stays |
| `session rm` | Delete the directory of an ended session, or of all with `--ended` |

## Finding elements

Elements are selected with the same XPath over the accessibility tree as in the [Locator API](./locators.md). `waydriver tree` prints that tree, and `waydriver query XPATH` prints the matches as JSON.

Commands that act on an element wait until exactly one match is visible and enabled, for 5 seconds unless `--timeout` says otherwise:

```sh
waydriver click "//Button[@name='Save']" --timeout 30s
waydriver wait "//Label[@name='Done']" --timeout 60h
waydriver wait "//Spinner" --hidden --timeout none
```

A command that fails says why on stderr and exits with 1, so `set -e` and `if` work as usual.

## What the app prints

```sh
position=$(waydriver logs --position)
waydriver click "//Button[@name='Export']"
waydriver wait-output "export finished" --from "$position"
```

`logs` prints the app's stdout, or its stderr with `--stderr`. `effects` prints the notifications the app sent and the links it asked to open, which never reach your desktop.

`waydriver exec COMMAND` runs another program inside the session's desktop, for example the app once more to test how it handles a second launch.

## The session directory

Everything a session leaves behind is in `~/.local/state/waydriver/sessions/<id>/`. `WAYDRIVER_STATE_DIR` moves it.

| File | Contents |
| --- | --- |
| `state.json` | How the app was started, its processes, and its exit code or signal |
| `stdout.log`, `stderr.log` | The app's output |
| `video.webm` | The recording, with `--video` |
| `screenshots/` | Screenshots taken without `-o` |
| `effects.jsonl` | Notifications and opened links, one JSON object per line |
| `helper.log` | Messages from waydriver, mutter and D-Bus, for when something goes wrong |

These are plain files that stay after the session ends, so any tool can read them. Nothing deletes them but `session rm`.

## The daemon

Connecting to a session takes a moment, so the first command that needs one starts a small daemon that keeps the connections open. There is nothing to manage: it exits by itself shortly after the last session ends.

Sessions don't depend on it. If it crashes or you run `waydriver daemon stop`, the apps keep running and the next command starts a new one. After installing another version of waydriver, commands ask you to do just that.
