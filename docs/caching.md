# Bundle Caching

Published bundles usually live on a network share. Reading a Python install or a Qt distribution over the network makes every start slow, and stops working when the share is unreachable. Envoy copies the bundles a command uses to local disk the first time it needs them, then runs from that copy. It also remembers the stack that ran, so that [a stack can start again when the share cannot be reached](#when-the-share-is-unreachable).

Your own checkouts are never cached: a bundle without a `.bundle` marker always runs from where it is. Published Bundles with version `dev` are mutable and are checked against their source before use.

## What happens on the first run

Bundles are copied up to four at a time. Their files go through one fixed set of copy threads (16), in the order the bundles asked for them, so the threads are not left idle between bundles, and each bundle is ready as soon as its own files are copied, without waiting for the others. Each bundle announces itself when it starts and again when it is done, and while any are copying, one line shows how far they have got:

```text
envoy: caching ext:pyside@6.11.1-envoy.1 (3802 files, 637.2 MB) on first use...
envoy: caching ext:python@3.11.9-envoy.2 (5767 files, 140.4 MB) on first use...
  2 bundles: 46% (358.2 MB of 777.6 MB)
envoy: cached ext:pyside@6.11.1-envoy.1 (637.2 MB) in 4.5 s
envoy: cached ext:python@3.11.9-envoy.2 (140.4 MB) in 7.7 s
```

The progress line is rewritten in place on a terminal and gone when the copies finish. When output goes to a file or a log, it is a line per bundle every few seconds instead.

- Only the bundles the command needs are copied. Without compiled Stack metadata, these are the bundle that defines the command, every bundle's `global_env.json`, and the bundles that supply an environment file the command loads. Listing or inspecting commands (`--list`, `--info`, `--which`, `--trace`, `--diagnose`) reads bundle metadata from the share and copies nothing.
- A copy is built in a staging directory next to the cache and moved into place only when it is complete. Interrupting envoy (Ctrl+C, a crash, a lost connection) never leaves a partial bundle behind.
- Later runs of immutable published versions find the copy with no scan or checksum of the share.
- If envoy cannot cache an immutable bundle, it prints one warning and runs that bundle from the share. A mutable `dev` Bundle that cannot be refreshed fails instead.

Two envoys that want the same missing bundle at once take turns: one copies it, the other waits and then reuses it.

## Compiled Stack metadata

`engit publish stack` can publish a binary `<name>.estackc` beside
`<name>.estack`. Envoy uses a valid sidecar automatically; a missing sidecar
keeps the existing behavior. A corrupt, unsupported, or mismatched sidecar
is ignored with a warning and Envoy reads the original Bundle metadata.
For portable command discovery, compilation requires the command definition
file to be named exactly `commands.json`, including lowercase letters.

The sidecar stores command definitions and the raw global and command
environment data from published Bundles. Envoy still applies environment
operations in order and expands variables when the command runs. A Bundle
whose only contribution is compiled environment data does not need copying
when that data does not refer to its Bundle or file path. References to
`__BUNDLE__`, `__BUNDLE_ENV__`, `__BUNDLE_NAME__`, or `__FILE__` keep the
owning Bundle in the cache selection. Checkout metadata remains live.
Bundle overrides use the ordinary live metadata path.

Development publishes with version `dev` are mutable. A Stack containing one
must be published with `engit publish stack --no-compile`; its Bundle metadata
is read from the source each time. Older sidecars containing `dev` metadata are
ignored. A `dev` Bundle requires its source to be reachable, even when it has
been cached. Envoy checks the source contents and refreshes the copy when
they change. If an earlier command is still using the old copy, the refresh
fails; stop that command and try again. With caching disabled, the Bundle
runs directly from its source. On Linux and macOS, symbolic links in a `dev`
Bundle must use relative targets that stay within the Bundle; absolute links
and links resolving outside it are refused rather than cached incorrectly.
An unresolved target containing `..` is also refused because its eventual
destination cannot be established safely.
On Unix, cached directory permissions follow the source, except that Envoy
adds owner write permission to the Bundle root so it can retire the entry.

If publication of a refreshed copy fails, Envoy attempts to restore the
previous copy. If restoration also fails, it reports the preserved copy's
location under `.recovery`; inspect it before removing or restoring it.

The sidecar matches the exact Stack file and the published Bundle identities
and versions resolved on the machine. It assumes published Bundle versions
are immutable; changing their contents in place is not detected. A snapshot
can retain compiled metadata for an uncached Bundle when the share is down,
but a command still needs every Bundle whose actual files it uses.
Older Envoy versions cannot use snapshots written by this version.

Compiled metadata can contain the same environment values as the published
Bundles. Administrators must ensure the Stack publication location is not
readable by people who should not read those values. On Unix, snapshot files
are created with owner-only access. On Windows, snapshot files inherit their
cache directory's permissions; restrict that directory to authorized users.

## Where the cache lives

By default the cache is `~/.envoy/cache` (`%USERPROFILE%\.envoy\cache` on Windows). Bundles are stored by name and version, so a cached bundle is easy to find:

```text
~/.envoy/cache/
  bundles/<ID segments>/<version>/        one bundle, ready to run
  bundles/app/envoy/<version>/            a version of envoy itself, copied by the launcher
  snapshots/stacks/                       the stacks that have run here, for working offline
```

Each colon-separated ID segment is a directory: `envoy:ext:python` at
`3.11.9` is stored under `bundles/envoy/ext/python/v3.11.9`. Numeric versions
with or without the initial `v` identify the same entry. If an ID segment
would occupy an existing version directory, or vice versa, the second entry
is refused without changing the first. Immutable Bundles that cannot be cached
run from their source. The `ID@version` notation shown by cache commands is
a display label, not a new Bundle ID input syntax.

The [launcher](launcher.md) keeps the envoy versions it runs in the same place, as the `app:envoy` entries that `en cache list` shows, and they are cleaned up the same way.

### Upgrading an existing cache

The hierarchical layout uses cache format 2. A format 1 cache must be
upgraded in place before this version can use it:

1. Stop **all** older Envoy processes using the cache, including launchers
   and applications with embedded Envoy. Ensure they remain stopped during
   the upgrade.
2. With the new Envoy executable, run `envoy cache upgrade --confirm-quiescent`.
   Use `--cache-root PATH` before `cache` if the cache is not at the configured root.
3. If both numeric aliases exist as separate directories, the upgrade refuses
   them without choosing between their contents. Resolve the duplicate
   deliberately and retry. Unrecognized entry paths are also left untouched
   and reported so they can be inspected before retrying. The cache
   filesystem must support hard links for atomic upgrade metadata.

The confirmation is the operator's assurance: the format marker cannot stop an
older process that already has the cache open. Older Envoy versions cannot use
the upgraded store and may run from source instead. The launcher may need the
network source to start the new executable before the upgrade.

If `store.json` is missing or invalid, Envoy cannot safely infer the cache
format. Stop all Envoy processes using it and restore the marker from a
matching backup, or move the entire cache directory aside and start a fresh
cache. Inspect the old contents before removing them; do not invent a marker.

Keep the cache on a local disk. If the directory is on a network location (a UNC path on Windows, an NFS or SMB mount on Linux), `envoy cache status` and `envoy --diagnose` warn about it: a cache there saves little, since every read still crosses the network, and file locks, which keep two envoys from copying the same bundle at once, are not reliable on some network filesystems. A home directory mounted over NFS is the usual cause; point `ENVOY_CACHE_ROOT` at a local disk instead.

## Settings

| Setting | Effect |
|---|---|
| `ENVOY_CACHE=on\|off` | Turn caching on or off. Wins over everything else |
| `ENVOY_CACHE_ROOT` | Directory holding the cache |
| `ENVOY_CACHE_MAX_IDLE_DAYS` | Days a bundle may go unused before it is removed. Default `30` |
| `ENVOY_CACHE_MAX_SIZE` | Size the cache may grow to, such as `500GB`. Unset means no limit |
| `ENVOY_CACHE_MAX_PATH` | The most characters a path in the cache may have, for machines where some programs cannot open the long paths Windows allows once long paths are on. It can only lower the limit, never raise what Windows allows. Unset means the machine's limit; see [Keeping a lower limit](team-administration.md#keeping-a-lower-limit) |
| `ENVOY_CACHE_THREADS` | Files copied at once, from 1 to 64, shared by every bundle being copied. Default `16`. A share with high latency may fill faster with more, and a busy one may do better with fewer; an unusable value means the default |
| `cache` user setting | `on` or `off`, set with `envoy --set-config cache=off` |
| `bundle_cache_dir` user setting | Directory holding the cache, when `ENVOY_CACHE_ROOT` is not set |
| `ENVOY_DISABLE_BUNDLE_CACHE=1` | Older way to turn caching off; `ENVOY_CACHE` takes precedence |
| `ENVOY_BUNDLE_CACHE` | Older name for the cache directory; `ENVOY_CACHE_ROOT` takes precedence |

Caching is on unless something turns it off. The order is `ENVOY_CACHE`, then `ENVOY_DISABLE_BUNDLE_CACHE`, then the `cache` user setting. `--ignore-config` skips the user settings for one run.

Three flags change the settings for a single run, and beat everything above: `--cache on|off`, `--cache-root PATH`, and `--no-prune` (see [the CLI reference](cli-reference/envoy.md#cache-management)).

## Warming a machine ahead of time

The first run of a command copies what it needs, which can take a few seconds to a minute on a slow share. To pay that cost in advance, for example from a login script or a scheduled task, warm the cache:

```powershell
en -s=studio --noop            # every published bundle in the stack
en -s=studio --noop python     # only what python needs
```

Nothing is launched. Bundles already in the cache are skipped, so running it again is quick. It exits with `1` if a bundle could not be cached, so a scheduled run shows up as failed.
When offline, warming fails if a required published Bundle is unavailable.
Command-specific warming can still succeed without a Bundle whose contribution
is entirely compiled, path-independent metadata.

## When the share is unreachable

Whenever a command runs, or is warmed with `--noop`, envoy remembers the stack it ran: its name, its version, and the bundles it lists, a few kilobytes under `snapshots/stacks/`. If the stack cannot be reached later because its share is down, envoy starts it from that memory, using the bundles already in the cache, and says so:

```text
envoy: the stack root \\fileserver\envoy\stack cannot be reached; using stack 'studio' (published 2026-09-27-222100) as it was 3 hours ago
envoy: not cached on this machine, so unavailable: ext:pyside@6.11.1-envoy.1
```

The commands that work are the ones whose bundles are in the cache. A bundle is copied the first time a command that uses it runs, so a command that has never run on this machine may need a bundle that is not here; the second line names such bundles, and a command that needs one is not found until the share is back. To get a laptop ready before it leaves the network, copy everything and remember the stack in one go:

```powershell
en -s=studio --noop
```

Looking at things works offline too: `--list`, `--info`, `--which` and `--diagnose` use the cached bundles (`--diagnose` says the stack came from a snapshot), and `--list-stacks` shows which stacks can start. They do not remember anything themselves, so they never write to the cache.

Envoy only falls back when the stack's location cannot be reached. These are still errors, because they mean the stack is wrong rather than away:

- A name the stack roots do not publish, while the roots can be reached. `en --list-stacks` shows what they do publish.
- A stack file that is invalid, that was removed from a folder that can be reached, or that cannot be read because access is denied. The share answered, so this is a permissions or publishing mistake, and quietly running the previous version would hide it from whoever made it.
- A stack that has not run on this machine with caching on, or that has no published bundle (nothing is remembered for one, since there is nothing in the cache to start it from), or whose bundles were all removed from the cache (the message says which).

`--set-stack` always needs the real stack, so that it never saves a value it could not check. `ENVOY_CACHE=off` turns the whole mechanism off.

Two things are not remembered, or cannot start offline:

- A stack with no published bundle is not remembered, because there is nothing in the cache to start it from; running one does not create the cache directory.
- A stack file on local disk that lists bundles on a share that is down does not start from memory. Envoy cannot tell a share that is down from a mistyped path, and would otherwise hide the mistake.

A stack chosen through `ENVOY_STACK_CONTEXT` is remembered under its name like any other, but a context is resolved by searching the stack roots, so it cannot start without them. When the roots cannot be reached, the command line says so and names the stacks it remembers (`en --list-stacks` lists them too); start one with `en --stack <name>`. Only the command line does this; the Python API does not look for a context stack that it cannot find.

The memory is refreshed each time a command runs with the share reachable and something has changed: the stack file, where one of its bundles is, or the version a bundle's marker states, so a bundle republished in place at the same path is followed. "As it was 3 hours ago" is the last time envoy read the stack from its share. While a stack runs from its memory, nothing in the cache is cleaned up (see [Cleaning up](#cleaning-up)). The Python API follows the same rule as for caching: `envoy.getEnvironment(...)` and `envoy.proc.Environment(...)` run from the cache, so they start a remembered stack too, while the functions that only look, such as `getBundles()`, read the share and nothing else.

A share that hangs instead of refusing the connection can make the first access wait for the operating system's own timeout before envoy falls back. On Linux and macOS, a stack root that is itself the mount point of a share looks reachable when the share is not mounted (the folder is there, and empty), so the name is reported as not published; keep `ENVOY_STACK_ROOTS` pointed at a folder inside the share, which is missing until it is mounted.

## Looking after the cache

```powershell
en cache status               # where it is, what is in it, when it was last pruned
en cache list                 # every entry, its size, when it was last used
en cache verify               # check each entry is complete
en cache prune --dry-run      # what the cleanup below would remove
en cache clear                # remove everything that is not in use
```

`verify` compares each entry with what was recorded when it was copied: no file missing or added, and the sizes add up. It does not read file contents. Envoy preserves a directory whose identity cannot be verified rather than replacing it. `en cache clear` reports entries it cannot safely remove separately from those in use; inspect them before removing them manually. Envoy copies a removed bundle again the next time it is needed.

These commands work on the cache directory alone, so they are fast and need no stack.

## Cleaning up

A bundle that nothing has used for 30 days (or `ENVOY_CACHE_MAX_IDLE_DAYS`) is removed. When a size limit is set, the least recently used bundles are removed until the cache fits.

Envoy does this itself: at most once a day it prunes in the background while your command runs (skip it with `--no-prune`), and it never removes a bundle that a running envoy is using. There is nothing to schedule. `en cache prune` runs the same cleanup on demand. A run that starts a stack from its memory while the share is down skips it, because the copies it runs from may be the only ones.

## Bundles that are not cached

A bundle runs from the share instead of the cache when:

- **It has no `.bundle` marker.** The marker is what gives a bundle its identity and version. Bundles copied to the share by hand, without publishing them through `engit publish bundle`, have none.
- **Its marker states no usable version.** A version must be made of letters, digits, `.`, `_`, `+`, and `-`.
- **A path inside it is too long for Windows.** While Windows long paths are off (the default), the longest path under the cache must stay within 250 characters; with them on, about 32,000. Envoy warns once, remembers the answer, and runs the bundle from the share without checking again. The note is forgotten when the cache is cleared, when the bundle goes unused for the idle period, and when long paths are turned on (the bundle is then cached the next time it is needed). A bundle that was cached while long paths were on is set aside in the same way when they are turned off: it runs from the share until they are back, and its copy is removed by the usual cleanup if it stays unused. Pick a shorter cache directory with `ENVOY_CACHE_ROOT`, publish the bundle with shorter paths, or ask an administrator to turn on Windows long paths (see [Long paths on Windows](team-administration.md#long-paths-on-windows)); `en cache status` and `en --diagnose` say whether they are on. The default `C:\Users\<you>\.envoy\cache` leaves room for the largest bundles in a typical studio, but a much longer directory, such as one under `%TEMP%`, may not. An administrator can also keep the limit below what Windows allows with `ENVOY_CACHE_MAX_PATH` (see [Keeping a lower limit](team-administration.md#keeping-a-lower-limit)); the warning then says that the variable set the limit, and `en cache status` prints a `Path limit:` line while it is set.
- **There is not enough free space** on the drive holding the cache. Bundles copied together are counted together: one that would fit on its own waits for the copies ahead of it to finish, and is refused only if it no longer fits.
- **The cache directory cannot be used**, for example because it is read-only.

`envoy --diagnose` shows where the cache is, whether it is on, what turned it on or off, how much it holds, and beside each bundle whether it is `[cached]`, `[not cached yet]`, `[refused: ...]` or `[never cached: ...]` and why.

## Several users or processes

Any number of envoys on one machine can share a cache directory safely: filling, reading, and pruning coordinate through lock files, and the operating system releases a lock if its holder dies.
