<p align="center">
  <img src="social-ducktable.png" alt="DuckTable" width="600">
</p>

# DuckTable

> **A fast, minimal desktop client for DuckDB. Query, browse, and edit your
> data. Nothing else.**

DuckTable speaks to [DuckDB Harbor](https://github.com/shreeve/duckdb-harbor)
and requires it. It never links DuckDB and never opens a database file
itself: it reaches every database through a Harbor server, a file on this
Mac or a remote by name, and Harbor owns the engine, the files, and the
versioning. Local files work through Harbor's spawn-on-demand, the same way
`harbor <file>` opens them.

## Screenshots

One window, three views — and three of the built-in themes. Click any
shot for full resolution.

**Structure** — every column with its type, attributes, and defaults,
and the table's DDL below, drawn as the engine would write it. *(Duck
Light theme.)*

[![Structure view](docs/shots/01-structure.png)](docs/shots/01-structure.png)

**Data** — 27k rows paged 5,000 at a time in 28ms, with row numbers,
right-aligned numerics, and NULL tags each one keystroke away. *(Paper
theme.)*

[![Data view](docs/shots/02-data.png)](docs/shots/02-data.png)

**Query** — a SQL scratchpad above live results. Statements wear bands
in the gutter, line numbers restart per statement to match the engine's
own `LINE n` diagnostics, and ⌘Enter sends the statement under the
caret. *(Midnight theme.)*

[![Query view](docs/shots/03-query.png)](docs/shots/03-query.png)

## Install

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

Releases are signed with a Developer ID and notarized by Apple. DuckTable
checks for updates once a day, and **DuckTable → Check for Updates…** checks
at once ([docs/UPDATES.md](docs/UPDATES.md)). To uninstall, run
`brew uninstall --cask ducktable`, or the installer again ending in
`| bash -s -- --uninstall`. Your settings (`~/.config/ducktable`) and your
databases stay.

To build from source: clone the repo and run
`ducktable/scripts/macos-app.sh release`; `scripts/install-local.sh` builds
and installs in one step, with the same swap.

Every build is signed with the Developer ID under one identifier,
`com.shreeve.ducktable`, and the build fails if the app or its executable
reports any other. macOS files an app's privacy decisions under that name, so
it never changes. Without the certificate, `SIGN=- scripts/macos-app.sh`
builds ad hoc ([docs/UPDATES.md](docs/UPDATES.md)).

## Databases by port

Choose **File → Open Database URL…** when Harbor is already listening on a TCP
port. Give the database a sidebar name, host, and port. `localhost`
connects directly; any other host makes DuckTable create the SSH tunnel:

```text
Name  Production
Host  foo.bar.com
Port  9494
```

DuckTable asks macOS's `/usr/bin/ssh` to forward a unix socket of its own to
`127.0.0.1:9494` as seen from `foo.bar.com`, then speaks Harbor through that
socket. The socket sits in Harbor's runtime directory, which only you can
enter, so no other user of the Mac reaches the database through the tunnel,
as any could through a loopback port. SSH runs unattended and honors
`~/.ssh/config`, keys, certificates, ProxyJump, ssh-agent, and the macOS
Keychain. Run `ssh foo.bar.com` once in Terminal if a host key or login still
needs confirmation.

macOS 15 and later gate each app's traffic to the local network, and the `ssh`
DuckTable starts counts as DuckTable. For a host on your LAN, macOS decides
per app and, when it asks, shows the reason the bundle gives
(`NSLocalNetworkUsageDescription`: SSH tunnels to Harbor servers on the hosts
you add). The answer lives under System Settings → Privacy & Security → Local
Network, in one DuckTable row that follows the app across updates because its
signing identifier is fixed. Terminal is exempt from that gate and an app is
not, so when `ssh host` works in Terminal and DuckTable's tunnel to the same
LAN host does not, look at that row first.

The SSH process belongs to that database connection. It uses protocol
keepalives, stays alive while queries still hold the connection, and is closed
and reaped when the database is closed, removed, replaced by another database,
or DuckTable exits. Removing the sidebar entry forgets only its connection
details; it never changes the database server.

The saved form is intentionally small:

```toml
[connection.production]
url = "http://foo.bar.com:9494"
```

For a local listener, save `http://localhost:9494`; DuckTable normalizes that
to IPv4 `127.0.0.1` when connecting. Use **File → Open Database File…** when
starting from a DuckDB filename instead of a port.

## Why Harbor-only

- One wire protocol, one type system, one EXPLAIN dialect.
- No C++ FFI, no bundled DuckDB, no engine version lock. The client is one
  app bundle with no DuckDB inside it.
- DuckDB's ATTACH and scanner ecosystem (SQLite, Postgres, MySQL, Parquet,
  CSV, JSON, Iceberg, DuckLake) means one engine already reads most of your
  data. DuckTable inherits all of it without a driver matrix.

## What it is not

No charting. No 30-driver matrix. No sync. No plugin ABI. The "lite" is the
feature.

## Stack

Rust and [gpui-kit](https://github.com/longbridge/gpui-kit): GPUI (Zed's
GPU-accelerated UI framework) with its component library, which supplies the
virtualized data table and code editor. Dependencies are pinned to crates.io
releases, except gpui-kit itself, which comes from a pinned commit of
[a fork](https://github.com/shreeve/gpui-kit/tree/patched/0.9.0) carrying a few
generic changes on top of the release; Harbor's protocol crates are built from
the sibling `harbor/` tree in this repository.

## Status

Early releases, moving fast. Working today: the fleet sidebar, the paged
data grid with filters and column control, the Structure view with DDL,
staged cell editing with a Sheets-style keyboard grammar, and the Query
scratchpad with per-statement send. Requires Harbor 0.44.2 or later. See
`docs/DESIGN.md` for the architecture, the interface and what is planned.

## License

MIT.
