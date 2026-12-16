---
title: Install the app and connect
description: Install the desktop app, open a database or a file, keep connections running in the menu bar, and build the app from source.
---

The desktop app opens the same databases as the command line, and shares its saved connections, passwords, SSH tunnels, Vault setup and saved queries.

## Install on macOS

1. [Download the app](https://github.com/clement-tourriere/dbcrust/releases/latest/download/DBCrust-macos-universal.dmg). It needs macOS 13 or later and runs on Apple Silicon and Intel.
2. Open the file and drag DBCrust to Applications.

It is signed and notarized by Apple. To update it, download the new version and replace the old one.

The first time, macOS may ask for two permissions: the local network, to reach databases on it, and the `dbcrust.store` keychain item, if the command line saved the password.

On Linux and Windows, [build it from source](#build-from-source).

## Open a connection

![The Connections page, with a searchable list and the details of one connection](/dbcrust/screenshots/gui-home.png)

The **Connections** page lists your saved connections, the recent ones and the database containers on this computer. Select one and press Enter.

To add one:

1. Press `⌘N` (`Ctrl+N` on Linux and Windows).
2. Choose an engine and fill in the fields, or use **Paste connection URL…**. A password in the URL is hidden at once.
3. Choose **Test** to check the connection, the login included. It saves nothing and opens no tab.
4. Choose **Save** to keep the connection, or **Connect** to open it. Connect alone does not save it: you find it under Recent.

No server? Choose SQLite, CSV, Parquet or JSON in step 2, then pick a file on your computer.

![The form for a new connection](/dbcrust/screenshots/gui-home-new.png)

| Field | What it does |
|---|---|
| Name | The name in the list. The command line uses the same name. |
| Environment | Marks the connection as Local, Development, Staging or Production everywhere it appears |
| Read-only | Refuses writes, and opens a PostgreSQL or SQLite connection in read-only mode. A lock shows it. |
| Encryption | The TLS mode and its options |

Passwords are never written with the connection. On macOS, DBCrust keeps them in your keychain. [Passwords and secret storage](/dbcrust/user-guide/secret-storage/) covers the other systems, and the password files of PostgreSQL and MySQL.

Read-only checks the text of your statements, and uses the server's own read-only mode where there is one. The page of [each engine](/dbcrust/engines/) says what applies.

A failed connection says why, with **Retry**, **Edit connection** and **Copy error** next to it. **Cancel** stops an attempt.

### Engines in the app

The released app has every engine of the released command line. S3, DynamoDB and CloudWatch Logs are only on the command line. DuckDB needs [a build of your own](#build-from-source).

### Containers

If you run databases in Docker, they are in the list too. DBCrust reads the login from the container. If it cannot reach one, **Connection details** shows what it tried and what to change. See [Docker containers](/dbcrust/advanced/docker-integration/).

### Vault

**Connect with Vault…**, under the list, asks for the address, the database and the role, and offers only what your token can use. See [HashiCorp Vault](/dbcrust/advanced/vault-integration/).

### Several at once

You can keep several connections open. A long query on one does not block the others. Each has its own color, shown on its tabs.

### Keys on this page

| macOS | Linux and Windows | What it does |
|---|---|---|
| `⇧⌘H` | `Ctrl+Shift+H` | Open the Connections page |
| `↵` | `Enter` | Connect |
| `⇧↵` | `Shift+Enter` | Connect read-only |
| `⌘E` | `Ctrl+E` | Edit |
| `⌘⌫` | `Ctrl+Backspace` | Remove. It asks you to confirm. |
| `Esc` | `Esc` | Cancel the attempt, clear the search or close the form |

## Close the window, keep the connections

When you close the window, DBCrust stays in the menu bar (macOS), the notification area (Windows) or the tray (Linux). Connections, tabs and running queries stay open. It asks the first time. Change it in **Settings → General**.

The icon's menu opens the window, a new query or a saved connection, and disconnects one or all. It shows names, never addresses or passwords. On macOS you can also hide the Dock icon while the window is closed.

Starting DBCrust again shows the window that is already running.

**On Linux**, the desktop must have a tray for such icons. KDE Plasma has one, and GNOME needs the AppIndicator extension. Without it, closing the window quits the app. If the tray disappears while the window is hidden, the window comes back after five seconds.

**To quit**, press `⌘Q` or `Ctrl+Q`, or use the icon's menu. DBCrust asks first if a query is running or a saved query has changes. It finishes files it is writing, keeps your open queries for the next start, then closes the connections.

Next: [query and inspect results](/dbcrust/desktop/workspace/).

## Build from source

This is for Linux, Windows and DuckDB. On macOS, the download above is enough.

You need Rust 1.91 or later and a copy of the repository. On macOS that is enough. On Debian or Ubuntu, install these first:

```sh
sudo apt install libxkbcommon-dev libwayland-dev libxkbcommon-x11-0 mesa-vulkan-drivers
```

Then, from the repository:

```sh
cargo install --path gui --bin dbcrust-gui --locked
```

Or with [mise](https://mise.jdx.dev/), which also caches builds:

```sh
mise run gui:dev        # run it
mise run gui:install    # install dbcrust-gui into ~/.cargo/bin
mise run gui:bundle     # macOS: create DBCrust.app
```

Without mise, `./bin/mise run gui:dev` works too.

To add DuckDB:

```sh
cargo install --path gui --bin dbcrust-gui --locked --features duckdb
```

**The window does not open on a Linux machine without a graphics card.** The app needs a Vulkan driver. With `mesa-vulkan-drivers` installed, set `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json`.
