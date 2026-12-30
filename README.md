<table>
<tr>
<td align="center" width="50%">
  <a href="harbor/"><img src="harbor/duckdb-harbor-social.png" alt="DuckDB Harbor" width="100%"></a>
</td>
<td align="center" width="50%">
  <a href="ducktable/"><img src="ducktable/social-ducktable.png" alt="DuckTable" width="100%"></a>
</td>
</tr>
<tr>
<td align="center" valign="top">
  <b><a href="harbor/">DuckDB Harbor</a></b> — many clients, one DuckDB, over plain HTTP.<br>
  One small binary that serves a DuckDB file to everything, and is its own modern shell.
</td>
<td align="center" valign="top">
  <b><a href="ducktable/">DuckTable</a></b> — the native macOS desktop face for Harbor servers.<br>
  Query, browse, and edit your data. Nothing else.
</td>
</tr>
</table>

---

Two products, one repo. DuckTable requires Harbor and builds Harbor's protocol
crates from the tree beside it, so the wire contract is checked on both sides
of every commit. Each directory is its own Cargo workspace with its own
version and releases: harbor tags are `v*`, DuckTable tags are `ducktable-v*`.

## Install Harbor

```sh
curl -fsSL https://raw.githubusercontent.com/shreeve/duckdb-harbor/main/install.sh | bash
```

or `brew install shreeve/tap/duckdb-harbor`. Uninstall with
`brew uninstall duckdb-harbor`, or the installer ending in
`| bash -s -- --uninstall`.

## Install DuckTable

The Mac app needs Apple silicon and macOS 12 or later. Pick one way; each
puts the same `DuckTable.app` in your Applications folder.

**One-command installer**

```bash
curl -fsSL https://raw.githubusercontent.com/shreeve/duckdb-harbor/main/ducktable/install.sh | bash
```

**Homebrew**

```bash
brew install --cask shreeve/tap/ducktable
```

**Download.** Get [`DuckTable.dmg`](https://github.com/shreeve/duckdb-harbor/releases/download/ducktable-updates/DuckTable.dmg),
open it, and drag DuckTable to Applications.

DuckTable updates itself. Uninstall it with
`brew uninstall --cask ducktable`, or the installer ending in
`| bash -s -- --uninstall`.

Uninstalling either leaves your databases, state, and settings.

MIT.
