# WebDAV storage

Iris connects to HTTPS WebDAV collections from **Settings → Connections → Cloud Storage**. Choose **WebDAV**, enter a display name, the collection URL, and a username and password, then select **Connect**. For example, a collection URL can look like `https://files.example.com/dav/`. Do not put credentials in the URL.

The current connection form uses HTTP Basic authentication. Iris accepts HTTPS URLs only, uses the configured environment proxy settings (for example `HTTPS_PROXY`), and does not follow redirects. A redirect is reported as an error rather than replaying an authenticated request at another URL.

## Credentials and disconnecting

The URL and display name are saved as account metadata; the username and password are stored in the operating system's credential store, not in Iris settings. At startup, Iris restores the account without opening the credential store or contacting the server. The first file operation loads the credentials; if loading fails, trying the operation again retries the load.

To remove a saved account and its credential, open the account's sidebar context menu and choose **Disconnect and Remove Account**. **Remove from Sidebar** only removes the visible sidebar entry; it does not disconnect the account.

## Supported operations

Iris uses WebDAV `PROPFIND` for listings and metadata, `GET` (including byte ranges) for reads, streaming `PUT` for writes, `MKCOL` for folders, and `DELETE`, `COPY`, and `MOVE` for the corresponding file operations. The server must support the requested method and the expected WebDAV responses; support can vary by server and permissions.

## Limits

- WebDAV connections require HTTPS and the connection form supports Basic authentication.
- Redirects are not followed. Check the collection URL and server configuration if the server redirects requests.
- Permanent deletion is supported; moving files to trash is not.
- The **Skip** and **Rename** conflict choices are unsupported and fail before the operation. For create-only writes, Iris sends a conditional request; the server must enforce that condition. Server-side `COPY` and `MOVE` use the WebDAV `Overwrite` flag. Iris does not claim conflict safety when a server ignores these conditions.
- `PUT` streams directly to the destination. If a transfer is interrupted, Iris cannot roll back the server-side write; check the destination before retrying.
