# syncnm

Keep `node_modules` in sync with `package.json` and lockfiles.

Like [direnv](https://direnv.net/), syncnm hooks into your shell and checks the project every time the prompt is displayed. When dependencies have changed, for example after `git switch` or `git pull`, it runs the install command of your package manager. Nothing is displayed when there's nothing to do.

| Package manager | Lockfile                                   |
| --------------- | ------------------------------------------ |
| npm             | `package-lock.json`, `npm-shrinkwrap.json` |
| Yarn            | `yarn.lock`                                |
| pnpm            | `pnpm-lock.yaml`                           |
| Bun             | `bun.lock`, `bun.lockb`                    |

`packageManager` in `package.json` takes precedence over the lockfile.

## Installation

```sh
cargo install --git https://github.com/nokazn/syncnm
# or
nix profile install github:nokazn/syncnm
```

## Setup

Add the hook at the end of your shell configuration, after version managers such as fnm.

```sh
# ~/.bashrc
eval "$(syncnm hook bash)"

# ~/.zshrc
eval "$(syncnm hook zsh)"

# ~/.config/fish/config.fish
syncnm hook fish | source
```

Then enable syncnm once in the root directory of each project.

```sh
cd path/to/project
syncnm install
```

Installing dependencies runs lifecycle scripts of the project, so the hook does nothing in projects where you haven't run `syncnm install`. Once enabled, scripts pulled later also run without confirmation. Enable only projects you trust.

`syncnm uninstall` also works in subdirectories. It disables the nearest enabled project, which is the one the hook syncs there.

### With direnv

Projects are enabled by path, so each clone and worktree needs `syncnm install`. To do it automatically, add this to `.envrc`.

```sh
# .envrc
use flake # if any. Put tools such as Node.js before syncnm

if has syncnm; then
  syncnm install --quiet
fi
```

`--quiet` only enables the project, and prints nothing if it's already enabled. Dependencies are synced by the hook, so it's still required in your shell configuration. Note that `direnv allow` then also allows the hook to run lifecycle scripts, and that the project is enabled again after `syncnm uninstall` unless you remove this from `.envrc`.

## Commands

| Command                        | Description                                            |
| ------------------------------ | ------------------------------------------------------ |
| `syncnm install [dir]`         | Enable the hook in the project, and sync it now        |
| `syncnm install --quiet [dir]` | Only enable the hook, silently if already enabled      |
| `syncnm uninstall [dir]`       | Disable the hook in the project, and remove its caches |
| `syncnm run [dir]`             | Sync once, regardless of the hook                      |
| `syncnm hook <bash/zsh/fish>`  | Print the hook for the shell                           |

## Cache

`node_modules` in use always stays in the project. Only those for the previous dependencies are kept in the cache directory.

| OS      | Cache directory                               |
| ------- | --------------------------------------------- |
| macOS   | `~/Library/Caches/syncnm`                     |
| Linux   | `$XDG_CACHE_HOME/syncnm` or `~/.cache/syncnm` |
| Windows | `%LOCALAPPDATA%\syncnm`                       |

By default, it's disabled for package managers which link files from a store shared by all projects, because installing again is fast and hardly uses the disk.

| Package manager              | Cache by default |
| ---------------------------- | ---------------- |
| npm                          | enabled          |
| Yarn                         | enabled          |
| Yarn with `nodeLinker: pnpm` | disabled         |
| pnpm                         | disabled         |
| Bun                          | disabled         |

It's never used for projects with workspaces, or when the cache directory is on another file system.

To change the defaults for all projects, create `~/.config/syncnm/config.toml` (`$XDG_CONFIG_HOME/syncnm/config.toml` if set, or `%APPDATA%\syncnm\config.toml` on Windows).

```toml
[cache]
# true or false for all package managers. Depends on the package manager if omitted
# enabled = true

# The number of caches to keep per project, excluding node_modules in use
max_generations = 5

# Days to keep caches since they were last used
max_age_days = 30
```

Caches which exceed either of the limits are removed the next time dependencies are synced. Expired ones of other projects are removed as well.

## How it works

- Dependencies in `package.json` (including workspaces), the lockfile and `pnpm-workspace.yaml` are compared with those at the last sync.
- `node_modules` for the previous dependencies is moved to the cache directory, and moved back when you return to them. See [Cache](#cache) for when it's used.
- If you change `node_modules` by yourself, such as with `npm install foo`, the install command runs once more on it to make sure that it's up to date. Changes which don't involve dependencies in `package.json` or the lockfile, such as `npm link`, are left as they are. To install from scratch, remove `node_modules`.
- If the install command fails or is interrupted, the previous `node_modules` is put back if it was moved to the cache. The hook doesn't retry until dependencies change. Run `syncnm run` to retry.
