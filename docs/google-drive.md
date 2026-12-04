# Google Drive

Iris connects directly to Google Drive from **Settings → Connections → Cloud Storage**. You provide the public OAuth client ID; Iris does not ship a shared client ID or require a client secret.

## Set up a connection

1. In your Google Cloud project, enable the Google Drive API and create an OAuth 2.0 client ID for a **Desktop app**. Configure Google's consent screen and test users if Google requires them for your project.
2. In Iris, select **Google Drive**, enter a display name and the client ID, choose an access scope, then select **Connect** and approve the request in your browser.
3. Iris uses PKCE and a temporary loopback callback on `127.0.0.1`. The refresh token is stored in the operating system's credential store; non-secret connection settings such as the client ID and granted scope are kept with the account configuration.

Do not enter a client secret or refresh token in the client ID field. Iris does not provide or manage your Google Cloud project or OAuth client.

## Choose an access scope

- **`drive.file` (default)** limits access to files Iris creates or files explicitly selected for Iris through Google's file picker. Iris does not currently include that picker, so existing files that were not previously made available to Iris may not appear. Uploading files and creating folders are supported with this scope.
- **`drive`** grants broad access to view, edit, create, and delete files in your Google Drive. Use it only if you need Shared drives or files not available with `drive.file`; the permission is broader than Iris's current feature set.

## Supported operations and limits

- Iris browses **My Drive** with either scope. With `drive`, a separate **Shared drives** sidebar location lists the shared drives your account can access; `drive.file` shows only My Drive. Disconnecting the account removes both locations. Listed Google Drive names containing `/` or `%` are escaped in virtual paths (for example, `Sales/EMEA` becomes `Sales%2FEMEA`, and a literal `%` becomes `%25`); the original name and Drive ID remain unchanged. When transferring to Drive, a file literally named `Sales%2FEMEA` targets `Sales%252FEMEA`, not `Sales/EMEA`. You can create Drive folders with `/` in the name; enter `Sales/EMEA` to create one folder, not nested folders. Uploads cannot create new files with `/` in the name, but an existing regular file with `/` can still be overwritten by its exact Drive ID. Files that require a Drive resource key are not supported.
- Iris transfers regular files and folders and creates folders. A Move verifies the destination before source cleanup; when the source is in Drive, it is moved to Google Drive Trash. Direct deletes and undoing the creation of an empty folder also use Trash; permanent deletion is not supported.
- Google Workspace documents can be downloaded as **DOCX** (Docs), **XLSX** (Sheets), **PPTX** (Slides), or **SVG** (Drawings). Other native Google file types are not exportable by Iris. Drive's export response limit is 10 MB per item, and Workspace exports do not support ranged reads.
- Access to each file still depends on the Google account's permissions and the scope you granted.

