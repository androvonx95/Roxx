# roxx

A memory-safe, GNU-free package manager for a custom Linux distribution.

## Features

- **Memory-safe**: Written entirely in Rust, no C/C++ dependencies
- **GNU-free**: No GNU coreutils or build tools required
- **Fast dependency resolution**: Uses PubGrub algorithm via `pubgrub` crate
- **Atomic operations**: Package extraction uses `rename(2)` for atomicity
- **Integrity verification**: Optional SHA-256 checksum validation
- **Simple package format**: Static binaries as `.tar.zst` archives

## Installation

```bash
cargo install --git https://github.com/androvonx95/Roxx.git
```

Or build from source:

```bash
git clone https://github.com/androvonx95/Roxx.git
cd Roxx
cargo build --release
# Binary at ./target/release/roxx
```

## Usage

```bash
# Install a package (with optional version constraint)
roxx install bash
roxx install "bash>=5.0.0"

# Remove a package
roxx remove bash

# List installed packages
roxx list

# Update registry cache
roxx update

# Dry-run (resolve deps without installing)
roxx install --dry-run bash

# Use custom registry
roxx --registry https://my-registry.example.com/packages.json install foo
```

## Commands

| Command | Description |
|---------|-------------|
| `install <pkg>` | Install package and dependencies |
| `remove <pkg>` | Remove installed package |
| `list` | List all installed packages |
| `update` | Download latest registry |

## Options

| Option | Description |
|--------|-------------|
| `--registry <URL>` | Registry URL (default: GitHub) |
| `--bin-dir <PATH>` | Install directory (default: `/bin`) |
| `--no-cache` | Skip cached registry |
| `--dry-run` | Resolve only, don't install |

## Package Registry Format

The registry is a JSON file with this structure:

```json
{
  "packages": {
    "bash": {
      "versions": {
        "5.2.15": {
          "dependencies": {
            "readline": ">=8.0.0",
            "ncurses": ">=6.0"
          },
          "url": "https://example.com/bash-5.2.15.tar.zst",
          "sha256": "optional-checksum"
        }
      }
    }
  }
}
```

## Data Locations

| Path | Purpose |
|------|---------|
| `/var/lib/roxx/installed.json` | Installed package database |
| `/var/lib/roxx/registry.json` | Cached registry |
| `/bin` | Default binary install directory |

## License

MIT