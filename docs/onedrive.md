# Connect OneDrive

1. In **Microsoft Entra admin center → App registrations**, register an application. Choose the account types you want to use. To allow both personal Microsoft accounts and work or school accounts, choose **Accounts in any organizational directory and personal Microsoft accounts**. Iris uses Microsoft's `common` sign-in endpoint; a single-tenant registration is not supported by this flow.
2. Under **Authentication**, add the **Mobile and desktop applications** platform with the redirect URI `http://localhost`. Use a public desktop client, not a Web or SPA registration. Iris uses PKCE and a local callback on a temporary port; do not create a client secret.
3. Under **API permissions**, add the Microsoft Graph **delegated** permission `Files.ReadWrite`. Iris explicitly requests the `offline_access` OAuth scope to receive refresh tokens; it does not need to be added as a Graph API permission. Your organization may require administrator consent for `Files.ReadWrite`.
4. In Iris, open **Settings → Connections**, select **OneDrive**, and enter a display name and the **Application (client) ID** from the app registration. Choose **Authorize in Browser** and finish in the system browser. Iris connects to the signed-in user's default drive.

Iris can list folders, read metadata and file bytes (including ranges), create folders, upload or replace files, move or rename items, and move deleted items to the recycle bin or delete them permanently. It does not connect SharePoint libraries or enumerate multiple drives. Uploads use Graph upload sessions with at most 10 MiB buffered per fragment; Microsoft service limits still apply.

Iris saves the refresh token in the OS credential store and keeps access tokens only in memory. **Disconnect** removes the saved connection and its local credential; it does not revoke consent at Microsoft. If sign-in works but no refresh token is returned, check the `offline_access` scope and authorize again.
