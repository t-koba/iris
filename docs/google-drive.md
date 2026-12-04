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
- Iris transfers regular files and folders and creates folders. A Move into Drive from another backend verifies the destination before removing the source. Direct deletes use Google Drive Trash; permanent deletion is not supported. Create Folder Undo preserves the Drive folder and reports incomplete Undo even after an empty listing: the later Trash request is not conditional on that listing, so a child could arrive between the two. If Undo cannot safely remove it, verify the folder contents and use explicit Trash if desired.
- You can rename files and folders and move them between folders within **My Drive** or within the **same Shared drive**. These operations preserve the Drive ID and support in-session Undo and Redo. New names entered for a rename cannot contain `/`; a move can keep an existing name containing `/`. Moves out of Drive, between Drive connections, or between My Drive and a Shared drive or two Shared drives are not supported. Iris checks all pages visible to the granted scope and refuses incomplete or ambiguous destination listings. A move cannot overwrite an existing item. Drive allows duplicate names, so this check cannot prevent another client from creating a same-named item concurrently.
- Google Workspace documents can be downloaded as **DOCX** (Docs), **XLSX** (Sheets), **PPTX** (Slides), or **SVG** (Drawings). Other native Google file types are not exportable by Iris. Drive's export response limit is 10 MB per item, and Workspace exports do not support ranged reads.
- Drive shortcuts appear as links. Iris uses Drive's reported target type only to show a folder icon or add a Workspace export extension in the listing. When you open a folder shortcut, Iris checks the shortcut and its direct target again. It opens only accessible folder targets when neither item is in Trash and both are in My Drive or in the same Shared drive. In My Drive, where Drive omits `driveId`, Iris verifies that both parent chains reach the account's exact root; a missing `driveId` alone is not proof. It does not follow chains of shortcuts or show incomplete folder results. The pane stays at the shortcut's path. Creating folders, uploading, or moving items inside that path changes the target folder's contents, subject to Drive permissions. Renaming, moving, or trashing the shortcut itself affects only the link.
- Iris can read and copy a file shortcut's current contents if the target is an accessible regular file or a supported Workspace document. The copy uses the shortcut's name, not the target's. Missing or stale type hints don't determine how Iris reads or exports the file. Iris doesn't follow broken links or targets requiring resource keys.
- Access to each file still depends on the Google account's permissions and the scope you granted.

