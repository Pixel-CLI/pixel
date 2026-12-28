# How Pixel runs a command plugin

API 1 uses the installed `pixel-plugin.toml` to decide which commands a
plugin serves. A repository can carry its own plugin and work offline.
The same rules apply to third-party and Pixel-CLI manifests. This decision
covers command plugins. [Brief probes](../specs/brief.md) have their own
execution rules.

## Keep the installation name stable

The manifest's `name` identifies the installation directory, the consent
records and any skill delivered under that name. Keep the existing names
`git`, `flow`, `recall`, `utilities` and `telemetry`. Requiring `pixel-*` or
`pixel-community-*` prefixes would change those keys on existing machines
without authenticating a publisher. Check the source when choosing what
to install. The skill installer separately protects the core skill names
`pixel` and `pixel-classify`.

For example, suppose `tools/pixel-plugin.toml` contains

```toml
name = "tools"
version = "1"
api = 1
description = "Drawing tools"
capabilities = ["command"]
run = "run"
commands = ["draw"]
```

| Manifest | Invocation | Arguments received by the executable |
| --- | --- | --- |
| As shown | `pixel draw sheet` | `draw sheet` |
| Omit `commands` or set it to `[]` | `pixel tools sheet` | `sheet` |

A nonempty list replaces the default command. Include `tools` explicitly
to serve it too. This lets one executable dispatch several commands while
preserving the argument list of older single-command plugins.

## Resolve one provider

1. Built-in commands win, including `check-release` and `search-history`.
2. Search `<repo>/.pixel/plugins/`, then `~/.pixel/plugins/`. A matching
   repository plugin shadows a user plugin. If trust or network consent
   is missing, stop and report it. Falling through would silently run a
   different program.
3. If neither tier provides the word, look for `pixel-<word>` on PATH.
   This executable has no manifest, so the shell environment determines
   what code is trusted there.

Within one tier, two providers for one word are an error naming both.
Installation rejects an occupied user slot or a conflicting command.
Use `pixel plugin list` to diagnose existing conflicts and remove or rename
one provider. Directory iteration order must never choose the winner.

## Match the API exactly

`version` identifies a plugin release. The integer `api` determines host
compatibility. The host exports `PIXEL_API=1` to the process. A manifest
declaring API 2 fails validation with

```text
`api` = 2, but this pixel speaks plugin API 1
```

Pixel cannot infer another API's argument or permission rules. Install a
plugin release supporting API 1 or upgrade to a host supporting the required
API. For an occupied user slot, uninstall the old copy before reinstalling.
A broken manifest at the requested name surfaces its error directly.
Discovery skips broken manifests under other names when looking for aliases.
Inspect those entries with `pixel plugin list`.

## Decide what to trust

- **Source.** A local directory or Git URL supplies its own program. For
  `github:owner/repo`, the default branch supplies the manifest and the latest
  release supplies the candidate binary. They can differ. Prefer a reviewed
  release tag such as `github:owner/repo@v1.2.3` for repeatable installs.
  The ref selects both the clone and the release lookup. A branch may have
  no matching release, and a movable tag alone cannot guarantee identical bytes.
- **Download.** Pixel checks the release asset against its published
  `.sha256`. A mismatch or malformed digest rejects the download.
  `--allow-unverified` permits a missing digest only. If the asset cannot
  be used, a program shipped in the clone can still run. Without one the
  plugin is installed but unrunnable. Check the install output before use.
  A digest from the same publisher detects changed bytes but cannot
  establish publisher identity. Keep pinning optional and require no
  signatures in API 1. Signature enforcement would need a trusted source
  of keys and rules for rotation and revocation.
- **Local trust.** Review a repository plugin before running
  `pixel plugin trust <name>`. Pixel checks the name and directory digest
  again on use. A changed digest requires renewed trust. For either
  manifest tier the resolved program must stay inside the plugin directory.
- **Network.** A command plugin declaring `network = true` also needs
  `pixel plugin enable <name>`. Consent is stored by name. This gate relies
  on the author's declaration. The process inherits the environment and
  runs with the user's permissions, without a network sandbox.

## Keep discovery local

Keep routing, compatibility and requested permissions in the manifest.
Keep consent on the user's machine. The built-in list of moved commands
provides installation hints. A future catalog could help users find
repositories, but giving it routing or trust authority would create a
second copy that can drift and make offline behavior harder to predict.

See the [manifest parser](../crates/pixel-plugin/src/manifest.rs),
[lookup](../crates/pixel-plugin/src/discover.rs),
[installation](../crates/pixel-plugin/src/install.rs) and
[asset verification](../crates/pixel-plugin/src/fetch.rs).
