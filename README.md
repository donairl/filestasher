# Filestasher

A desktop file explorer for S3 and S3-compatible storage (AWS S3, MinIO, Ceph,
Cloudflare R2, Wasabi, and others), for SFTP servers over SSH, directly or
through jump hosts, and for FTP and FTPS servers, written in Rust with a
[Slint](https://slint.dev) UI.

## Features

- Saved server profiles: add, duplicate, edit, delete, and test the connection
  before saving.
- Several servers connected at once, each in its own tab.
- Browse buckets and folders. Large folders load 1000 entries at a time as you
  scroll.
- Sort by name, size or modified time by clicking a column title. The default
  is newest first.
- Search the current folder by name.
- Type or paste a location into the bar above the list and press Enter to go
  there.
- Upload files, with multipart upload for files larger than 32 MiB.
- Transfers run four files at a time on S3 and SFTP, and a multipart upload
  sends four parts at a time. FTP has one transfer connection per server, so
  its files go one by one.
- Download files and whole folders.
- Image preview: double-click a PNG, JPEG, GIF, BMP, WebP, ICO or SVG file.
  Previous / Next (or the arrow keys) step through the folder's images.
- Text editor: double-click a text file, on the server or in the local pane,
  to edit it in a pop-up with line numbers. Ctrl+S saves, Ctrl+F finds text (F3 next, Shift+F3
  previous), Esc closes. Files over 2 MB open read only, showing their first
  2 MB; only that part is downloaded. SVG files open as text with "Edit as
  Text" in the right-click menu.
- Right-click menu on the file list: open, preview, download, copy the path or
  the `s3://` URI to the clipboard.
- Copy, cut and paste files and folders (Ctrl+C, Ctrl+X, Ctrl+V, the
  right-click menu or the Paste button): within a server, between buckets,
  and between servers in different tabs.
- S3 share links: a download link that works without credentials for 1 hour,
  1 day or 7 days, copied to the clipboard.
- Create and delete S3 buckets from the bucket list.
- Local folder pane on the right, with sortable columns, image preview and a
  right-click menu to rename, delete and create folders. Drag files and folders from it onto the S3 list to upload,
  or from the S3 list onto it to download.
- Both side panels can be hidden, and resized by dragging their handles.
- Asks before overwriting when a file already exists at the destination.
- Create folders. Rename files and folders.
- Keyboard: F5 refresh, Backspace up, Enter open, Delete delete, F2 rename,
  Ctrl+C / Ctrl+X / Ctrl+V copy, cut and paste. They act on the list clicked
  last, the server list or the local pane. Ctrl+H shows or hides hidden files.
- Hidden files (names starting with a dot) are shown dimmed. The eye button,
  or Ctrl+H, leaves them out of both lists; the choice is remembered.
- Delete files and folders, always after a confirmation.
- Transfer progress in the status bar.

Not supported yet: drag and drop from other applications, copy and paste
between the local pane and a server (use upload and download), objects over
5 GB in a server-side copy or rename.

## Requirements

- Rust 1.85 or newer (the crate uses the 2024 edition).
- A C compiler, needed to build the TLS backend.
- On Linux, a running XDG desktop portal for the file dialogs. Most desktop
  environments provide one.

## Build and run

```sh
cargo run --release
```

The binary is written to `target/release/filestasher`.

## Usage

1. Click **Add** and fill in the server details, then **Test Connection** and
   **Save**.
2. Double-click a server, or select it and click **Connect**. Each connection
   opens in a new tab.
3. Double-click a bucket or folder to open it. **Up** goes one level back.
4. Click a row to select it. Ctrl+click selects several rows, Shift+click
   selects a range. The keyboard shortcuts act on the list clicked last.
5. Use **Upload**, **Download**, **New Folder** and **Delete** on the toolbar.

### Server settings

| Field          | Notes                                                           |
| -------------- | --------------------------------------------------------------- |
| Name           | Label shown in the sidebar and on the tab.                      |
| Endpoint URL   | Must start with `http://` or `https://`. Leave blank for AWS.   |
| Region         | Defaults to `us-east-1` when blank.                             |
| Access key     | Required.                                                       |
| Secret key     | Required.                                                       |
| Default bucket | Optional. The tab opens this bucket directly on connect.        |
| Path-style     | Enable for MinIO, Ceph and most self-hosted servers.            |

Set a default bucket when the credentials are not allowed to list buckets.

### SFTP (SSH) settings

Choose **SFTP (SSH)** as the protocol to browse a server over SSH.

| Field         | Notes                                                              |
| ------------- | ------------------------------------------------------------------ |
| Host          | `user@host` or `user@host:port`. Port 22 when left out.            |
| Password      | Login password. Also the passphrase of the key file. Optional.     |
| Key file      | Private key. Blank tries `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa`. |
| Start folder  | Folder the tab opens in. Blank opens the home folder.              |
| Jump host     | Optional `user@host:port` to tunnel through, like `ssh -J`. Several hosts, comma separated, are chained in order. |
| Jump password | Password for the jump hosts. Blank uses **Password**.              |

Logins are tried in this order: the key file, when one is set; the keys in
the running ssh-agent (`SSH_AUTH_SOCK`; Pageant on Windows); the default keys
in `~/.ssh`, when no key file is set; the password; and keyboard-interactive.
The same order is used on the jump hosts. With keyboard-interactive the server
asks questions, such as a one-time code: the app shows them in a dialog. A
single hidden password question is answered with **Password** once, without
asking. Certificates held by the agent are not used.

Host keys are checked against `~/.ssh/known_hosts`: for a host seen for the
first time the app shows the key fingerprint and asks before adding it, and a
host whose key changed is refused.

### FTP and FTPS settings

Choose **FTP**, or **FTPS (FTP over TLS)** for an encrypted connection.

| Field        | Notes                                                              |
| ------------ | ------------------------------------------------------------------ |
| Host         | `user@host` or `user@host:port`. Port 21 when left out; without a user the login is `anonymous`. |
| Password     | Login password.                                                    |
| Start folder | Folder the tab opens in. Blank opens the folder the server logs you into. |

FTPS is explicit TLS (`AUTH TLS`, usually on port 21), in passive mode, with
both the commands and the files encrypted. The server certificate is checked
against the system's trusted certificates and the host name, like a browser
does; a self-signed certificate is refused. Implicit FTPS (port 990) is not
supported.

> **Security:** plain **FTP** sends the password and the files unencrypted.
> Prefer FTPS or SFTP when the server offers them.

## Configuration file

Profiles are stored in `servers.toml` inside the user configuration directory:

| Platform | Path                                                     |
| -------- | -------------------------------------------------------- |
| Linux    | `~/.config/filestasher/servers.toml`                     |
| macOS    | `~/Library/Application Support/filestasher/servers.toml` |
| Windows  | `%APPDATA%\filestasher\servers.toml`                     |

```toml
[[servers]]
name = "minio-dev"
endpoint = "http://localhost:9000"
region = "us-east-1"
access_key = "..."
secret_key = "..."
path_style = true
bucket = ""

[[servers]]
name = "app-server"
protocol = "sftp"
host = "deploy@10.0.0.5"
key_file = "~/.ssh/id_ed25519"
jump = "ops@bastion.example.com:2222"
bucket = "/var/www"

[[servers]]
name = "old-nas"
protocol = "ftp"
host = "backup@192.168.1.20"
password = "..."
```

Secret keys and passwords are written encrypted (AES-256-GCM); in the file
they look like `secret_key = "enc:v1:…"`. The key is `servers.key` in the same
folder, made on the first save. A value typed in by hand as plain text is
accepted and encrypted the next time the application starts.

To move profiles to another computer, copy both `servers.toml` and
`servers.key`. Without the key file the passwords cannot be read and have to
be entered again.

> **Security:** the encryption keeps passwords out of sight and out of a
> `servers.toml` that is shared or backed up on its own. It does not protect
> against someone who can read the whole folder: with `servers.key` they can
> decrypt everything. On Unix both files are created with mode `0600`. Do not
> commit or share `servers.key`.

## Behaviour notes

- Folders are S3 key prefixes separated by `/`. **New Folder** writes an empty
  object whose key ends in `/`.
- Deleting a folder deletes every object under its prefix. This cannot be
  undone.
- Downloads go to a folder you pick. Object keys that would escape that folder,
  such as keys containing `..`, are skipped and counted in the status message.
- On SFTP and FTP, folders are real folders and a whole folder is listed at once.
  Deleting a link to a folder removes the link, not what it points to; a
  linked folder cannot be downloaded as part of a folder download.
- A file that fails during an upload or download is skipped; the rest of the
  batch continues and the status bar reports how many failed, with the first
  error.
- **Cancel** in the status bar stops all running transfers. The file that was
  in progress is removed again; files already transferred stay. On S3, a
  cancelled large upload is aborted, so its parts do not stay on the server.
  Only when the app quits before the abort is sent do they remain, until the
  bucket's lifecycle rule for incomplete multipart uploads removes them.
- S3 uploads get a `Content-Type` guessed from the file extension, so a
  bucket that serves a static site sends `.html`, `.css` and images correctly.
- **Rename** is in the right-click menu. It refuses a name that is already
  taken. S3 has no rename: every object is copied to its new key and the old
  one deleted, so renaming a large folder takes one request per object, and
  objects over 5 GB cannot be renamed.
- The editor opens UTF-8 text files. Binary files are refused with a
  message; files over 2 MB open read only with their first 2 MB. **Save** asks first, then overwrites the file itself
  (on a server: uploads it again), and warns when the file changed since it
  was opened. Line endings (LF or CRLF) are kept. A local file that cannot be
  written opens read-only.
- **Paste** never replaces anything: when an item with the same name exists in
  the destination folder, nothing is pasted. A folder cannot be pasted into
  itself.
- Within one tab, a move is a rename on SFTP and FTP, and on S3 within one
  bucket. An S3 copy within one tab, also to another bucket, is done by the
  server. Everything else, such as a copy between two servers, is downloaded
  to a temporary file and uploaded again, file by file. A move deletes the
  originals only after everything was copied. A cut is pasted once.
- **Cancel** in the status bar also stops a paste; what was copied so far
  stays, and the originals of a move are kept.
- A share link is signed with the profile's keys and works for anyone who has
  it, until it expires. It cannot be revoked early, except by changing those
  keys. S3 allows at most 7 days.
- **New Bucket** and **Delete Bucket** appear in the bucket list. Deleting
  asks for the bucket name to be typed, and works only on an empty bucket.
  On AWS a new bucket is created in the profile's region.
- Deleting in the local pane deletes the files for good; nothing goes to the
  trash. A link is deleted itself, not what it points to.
- Errors are shown in the status bar of the tab.

## Project layout

| Path            | Purpose                                                    |
| --------------- | ---------------------------------------------------------- |
| `src/main.rs`   | Application state, UI callbacks, background jobs.          |
| `src/s3.rs`     | S3 operations on top of `aws-sdk-s3`.                      |
| `src/sftp.rs`   | SFTP operations and SSH jump hosts on top of `russh`.      |
| `src/ftp.rs`    | FTP and FTPS operations on top of `suppaftp`.              |
| `src/clip.rs`   | Copy and move: plans and runs a paste.                     |
| `src/remote.rs` | Picks S3, SFTP or FTP for a tab.                           |
| `src/config.rs` | Server profiles, load and save.                            |
| `src/editor.rs` | Text file detection and line endings for the editor.       |
| `src/util.rs`   | Size and time formatting, prefix navigation, safe paths.   |
| `ui/app.slint`  | Window, sidebar, tabs, file list and dialogs.              |

S3 calls run on a tokio runtime, and results are applied on the UI thread, so
the window stays responsive during transfers.

## Releasing

Pushing a tag that starts with `v` runs `.github/workflows/release.yml`. It
builds the Linux, Windows and macOS binaries and attaches them to a GitHub
release for that tag:

```sh
git tag v0.1.0
git push origin v0.1.0
```

The release gets `filestasher-<tag>-linux-x86_64.tar.gz`,
`filestasher-<tag>-windows-x86_64.zip`, and
`filestasher-<tag>-macos-aarch64.tar.gz` (Apple silicon) and
`filestasher-<tag>-macos-x86_64.tar.gz` (Intel). Keep the tag in step with
`version` in `Cargo.toml`.

The macOS binaries are not signed or notarized. After unpacking, remove the
quarantine flag once, or macOS refuses to open the file:

```sh
xattr -d com.apple.quarantine filestasher
```

## Tests

```sh
cargo test
```

The unit tests cover the configuration file and the pure helpers. The tests
marked `#[ignore]` need a real S3, SFTP or FTP server; each one says which
environment variables it reads. For S3, any compatible server works, such as
a local MinIO:

```sh
S3_TEST_ENDPOINT=http://localhost:9000 S3_TEST_ACCESS_KEY=minioadmin \
S3_TEST_SECRET_KEY=minioadmin cargo test s3_parallel -- --ignored
```
