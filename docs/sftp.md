# Browse files over SFTP

Iris can browse an SFTP server directly, without mounting it in your operating system. This read-only connection is separate from the SSH mapping used for accelerated transfers from mounted SMB/NFS shares.

## Save and open a location

1. Open **Settings → Connections** and find **Saved SFTP locations**.
2. Enter the host (without a URL scheme or port), port, username, and an absolute path on the server. Port 22 is the usual default; leaving the username blank uses your local username.
3. Choose an authentication method:
   - **SSH Agent** uses your running SSH agent.
   - **Default private key** searches the default key files under `~/.ssh`; enter its passphrase if required.
   - **Identity file** uses a private key at an absolute local path; enter its passphrase if required.
   - **Password** uses the server account password.
   SSH agent authentication works on Unix-like systems (via `SSH_AUTH_SOCK`) and on Windows via the OpenSSH agent pipe `\\.\pipe\openssh-ssh-agent` (the OpenSSH Authentication Agent must be running with your key loaded). On other platforms it is not supported: the setup list omits it for new locations, and opening a saved location that uses it shows an explicit message. The saved location is kept unchanged; edit the location and choose another authentication method to open it there.
4. Save the location. Saving only records the settings; it does not connect to the server. The location then appears under **SFTP** in the sidebar. Select it to connect and open the server-resolved root. Iris allows 30 seconds for SSH login and SFTP initialization, including for mapped transfers. This deadline does not limit the transfer itself. Use **Cancel** beside the connecting row to stop an in-progress open.

If the SSH connection or its SFTP channel has closed, or an SFTP request timed out, select the location again to reconnect. Iris returns tabs from the previous session to Home before opening the new root.

When editing a saved location, a blank secret field keeps the existing credential only when its login identity is unchanged: host, port, username, authentication method and, for **IdentityFile**, the key path. A base-path-only change does not change the login identity. Changing a password login requires entering its new password; changing the identity-file path drops the old key passphrase, which must be entered again if the new key is encrypted. Editing or removing a location closes its active session; tabs that were viewing that session return to Home.

## Security and credentials

Iris verifies the SSH host key against the SSH `known_hosts` trust source. Unknown or changed keys are rejected; Iris does not automatically accept a host key. Verify the key through a trusted channel and add it using your normal SSH tooling before trying again. SSH host-certificate CA trust is not supported.

Passwords and private-key passphrases are stored only in the operating system's credential store. The saved connection configuration contains non-secret settings and an opaque credential reference, not the secret itself. If saved credentials cannot be read, the connection remains saved but cannot authenticate. Restore access to the OS credential store, or enter a replacement credential after the store is available.

During an SFTP-to-local copy, Iris validates server-supplied entry names and opens destination directories without following symlinks or reparse points, preventing remote names or link substitutions from redirecting writes through a path. This is not a sandbox against local filesystem changes: an opened directory handle follows the same directory if a local process renames it, so a process with permission to move the selected root or a descendant can relocate an in-progress download. Keep the destination tree stable while copying.

## Browse and copy out

SFTP locations use Iris's paginated listing and file preview. A large directory's first page is returned separately; continuation reads use a small ordered request window to reduce round trips on high-latency connections. Use the regular Copy operation to copy files or folders from SFTP to a local destination. For whole regular files with a known size, Iris requests several blocks at once and rejects a length mismatch. Range previews request only the selected bytes. Sidebar SFTP locations are read-only: uploads, delete, rename, and Move are unavailable there. [Mapped transfers](../README.en.md) are separate: they can write to a temporary file on a mounted share over SFTP.

A failed connection may indicate incorrect saved settings or credentials, an unavailable server, or an untrusted SSH host key. Iris shows a general error rather than exposing connection details or credentials.
