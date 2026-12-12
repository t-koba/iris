# Connect OneDrive or a SharePoint document library

Choose **OneDrive** for the signed-in user’s default drive, or **SharePoint** for one document library in a SharePoint site. Teams channel files are stored in SharePoint; search for the relevant site and choose its library. OneDrive does not search SharePoint sites or let you choose another drive. SharePoint site search supports work or school accounts only, not personal Microsoft accounts.

## Register a Microsoft Entra desktop app

1. In **Microsoft Entra admin center → App registrations**, register a public client. For OneDrive, choose **Accounts in any organizational directory and personal Microsoft accounts** to allow both account types. For SharePoint, choose **Accounts in any organizational directory**. Iris uses Microsoft’s `common` endpoint for OneDrive and `organizations` for SharePoint rather than a tenant-specific endpoint.
2. Under **Authentication**, add the **Mobile and desktop applications** platform and register `http://localhost` as the redirect URI. Iris uses PKCE and listens on a temporary local port. Do not create a client secret or use a Web or SPA registration.
3. Under **API permissions**, add Microsoft Graph **delegated** permissions: `Files.ReadWrite` for OneDrive, and `Sites.Read.All` plus `Files.ReadWrite` for SharePoint. Both flows also request the `offline_access` OAuth scope for refresh tokens. Your tenant may require administrator consent.

For SharePoint, delegated `Sites.Read.All` permits Iris to read documents and list items in all site collections available to the signed-in account, not just the library selected in Iris. Choosing a library limits which drive Iris connects to; it does not narrow this Microsoft permission. File operations remain subject to the signed-in user’s access and tenant policy.

## Connect in Iris

Open **Settings → Connections**, select **OneDrive** or **SharePoint**, and enter a display name and the registered **Application (client) ID**. Choose **Authorize in Browser** and sign in. OneDrive connects to the default drive once Iris verifies it. For SharePoint, search for a site by name, choose a result, choose one of that site’s document libraries, then click **Connect Library**. Use **Load More Sites** or **Load More Libraries** when shown to see additional results. To connect another library, add a separate SharePoint connection.

Before you click **Connect Library**, Iris keeps the SharePoint picker’s tokens only in memory. Canceling, closing the picker, or switching providers discards that session without saving a connection. Once Iris verifies the selected library, it saves the refresh token in the OS credential store under a separate SharePoint entry and saves the nonsecret connection metadata, including the site and drive IDs, in configuration. Access tokens stay in memory. **Disconnect** removes the saved connection and its local credential; neither canceling nor disconnecting revokes consent at Microsoft. If Microsoft does not return a refresh token, check `offline_access` and authorize again.

## File operations

For visible image tiles in OneDrive and SharePoint, Iris can use a Microsoft Graph thumbnail instead of reading the original. If no thumbnail is available, Iris generates one from the file, which may require downloading it. Small files can go straight to that path. Full previews, video duration and PDF page counts still use the original file.

Iris can list folders, read metadata and file bytes (including ranges), create folders, upload or replace files, move or rename items, and move deleted items to the recycle bin or delete them permanently. Uploads use Graph upload sessions with at most 10 MiB buffered per fragment; Microsoft service limits still apply.

For cross-provider moves from OneDrive, Iris verifies the copy and sends the source file to the recycle bin only if its revision still matches the one recorded before copying. If the revision changed or cannot be confirmed, Iris leaves both the source and the copied destination and reports that the move could not finish. Iris does not recursively delete OneDrive source folders during these moves. A folder move can therefore be incomplete even when its files were copied. Explicit **Delete Permanently** still bypasses the recycle bin.
