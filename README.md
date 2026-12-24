# OxidiZip

**English** | [Русский](README.ru.md)

An archive manager written in Rust with GTK4. No libadwaita and no KDE or GNOME libraries, only GTK4
itself.

## Install

### Arch Linux (updates through pacman)

Add the repository to the end of `/etc/pacman.conf`:

```ini
[oxidizip]
SigLevel = Optional TrustAll
Server = https://github.com/jalioba/OxidiZip/releases/latest/download
```

Then install:

```bash
sudo pacman -Syu oxidizip
```

New versions arrive with your normal `sudo pacman -Syu`.

The packages are not GPG-signed: `TrustAll` means pacman trusts whatever this GitHub repository
publishes. Add the repository only if that is acceptable to you.

### Other distributions (curl)

```bash
curl -fsSL https://raw.githubusercontent.com/jalioba/OxidiZip/main/install.sh | sh
```

This puts the latest release into `~/.local` without `sudo`. Run it again to update. It needs x86_64,
glibc 2.39 or newer, GTK 4.12 or newer, `7z` and `bsdtar`; the script tells you what is missing.

Use 7-Zip 25.01 or newer. Older releases have symlink vulnerabilities in extraction
(CVE-2025-11001, CVE-2025-55188) that OxidiZip cannot block, unless your distribution has backported
the fixes. The installer warns when it sees an older version.

To remove it:

```bash
curl -fsSL https://raw.githubusercontent.com/jalioba/OxidiZip/main/install.sh | sh -s -- --uninstall
```

### From source

Requires Rust 1.92+, GTK 4.12+, `7zip` and `libarchive`.

```bash
cargo build --release
```

```bash
cargo test
```

The tests also need `python3`.

## Features

- Open, browse folders, search, sort, and open a file from inside an archive.
- Extract everything or a selection, and test integrity.
- Create 7z, zip, tar, tar.gz, tar.bz2, tar.xz and tar.zst.
- Add files (to the archive root, with confirmation before replacing) and delete them in zip and 7z.
- Passwords: 7z (file names encrypted too) and zip (AES-256, ASCII passwords only). The password
  never appears in process arguments.
- Old zip files with CP866 or CP1251 file names.
- Drag and drop files into the window.

```
oxidizip [ARCHIVE]
oxidizip --extract-here ARCHIVE...
oxidizip --extract-to ARCHIVE
oxidizip --add FILE...
```

The interface is currently in Russian only.

## Formats

OxidiZip reads what 7-Zip and libarchive read: 7z, zip, rar, tar.*, gz, bz2, xz, zst, iso, cab, deb,
rpm, cpio, wim and others. RAR is read-only (on Debian and Ubuntu it also needs the `7zip-rar` package). ACE and StuffIt are not supported.

## Not there yet

- Dragging files out of the window.
- Adding into a subfolder inside an archive.
- Reading a single file from a tar without unpacking the whole archive.
- File manager context menu entries.
- A real progress bar for creating and testing tar archives.

## How it works

| File | Contents |
|---|---|
| `src/lib.rs` | engine: open, extract, create, modify |
| `src/backend.rs` | `7z` and `bsdtar` commands and output parsing |
| `src/runner.rs` | processes: cancel, progress, password over stdin |
| `src/staging.rs` | checking extracted files and moving them into place |
| `src/main.rs`, `src/dialogs.rs` | GTK4 interface |

Extraction goes into a temporary folder inside the destination. Links that point outside the archive
and special files are dropped, setuid and setgid bits are cleared, and only then are files moved into
place.

## Releasing

Set the version in `Cargo.toml` and `packaging/arch/PKGBUILD`, commit, then push a matching tag such
as `v1.0.0`. GitHub Actions builds the archive for `install.sh` and the pacman repository.

## License

[MIT](LICENSE)
