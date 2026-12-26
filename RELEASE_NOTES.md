# Iris — first public release

Iris is a cross-platform file manager for local disks, network shares (SMB/NFS), read-only SFTP, S3, pCloud, Google Drive, OneDrive and HTTPS WebDAV. Use two panes and tabs to compare folders, or drag files over a folder to see whether dropping them will copy or move them.

Preview photos, embedded RAW images, videos and PDFs. Iris skips automatic previews for files marked online-only. On Linux, Iris can share local thumbnails with the desktop if you allow unencrypted caching.

Search subfolders by name, file details, GPS area or PDF text. Results appear as Iris scans, without a saved index. PDF search can miss text and doesn’t perform OCR.

**Native screen-reader support is not available yet.**

## Downloads

- **macOS 14 or later, Apple Silicon (arm64) only:** `Iris-macos.zip` (app) or `Iris-macos.pkg` (installer).
- **Linux x86_64:** `iris_<version>_amd64.deb` for Debian/Ubuntu, or `Iris-linux-appdir.tar.gz` (an AppDir archive, not an AppImage); tested on Ubuntu 24.04 LTS x86_64.
- **Windows x64:** `Iris-windows.zip` (portable) or `Iris-windows-setup.exe` (per-user installer). Both require Microsoft's Visual C++ Redistributable for Visual Studio 2015–2022 (x64).

Verify the matching `.sha256` file before installation. Read the OS warnings at the end of this page before opening the download.

## Before using it with important files

This is Iris's first public release. **Keep backups of irreplaceable data** and try operations on disposable copies first. Available operations vary by connection.

- **Delete:** Check the paths and whether deletion is permanent. Large selections show only the first five paths. If Trash becomes unavailable, Iris stops rather than deleting permanently.
- **Overwrite:** The choice applies to one conflict unless you select **Apply to all remaining conflicts** and **Overwrite all**. Allow space for the previous contents on local disks and NFS. If recovery fails, check the backup path in the error before retrying.
- **Links:** Iris copies local symbolic links as links or refuses the copy. On Linux and macOS, dragging a link uses the disk holding the link, not its target, to choose Copy or Move. It doesn’t follow destination links when merging folders or overwriting files.
- **S3:** Moves require a non-null version ID on standard AWS endpoints and cannot be undone. Custom endpoints need confirmed support for conditional writes to create files.

### Transfers and recovery

If a stream to local storage exceeds its declared size, Iris stops the write instead of waiting for the source to close. When a transfer finishes, Iris refreshes affected folders in both panes. **Jobs** shows transfer progress. At “Finishing…”, Iris has read all the bytes but may still be saving or checking the copy. Reads and transfers pause at safe checkpoints. A move can finish verification while paused, but waits before removing the original. On Linux and macOS, Iris keeps the original if it detects changes to the copy during the final save or before moving the original to Trash. Cancel doesn’t roll back completed files. If a move stops, **check both locations** before retrying.

After restarting, reconnect the drive or account (same drive letter on Windows), then choose **Resume** in **Jobs**. Undo covers only files transferred after resuming. Wait for each Undo or Redo to finish. On Linux, undoing a file copy requires a user-owned Trash on the same filesystem.

Select an SFTP location again to reconnect if the server closes the SFTP session or the SSH connection. Setup times out after 30 seconds. Whole-file SFTP downloads can request several blocks at once. For mounted SMB/NFS shares, enable SSH transfers **only if both paths refer to the same files and changes are visible in both directions**. Eligible copies and moves use SFTP in either direction. Uploads check that SSH can see the temporary file on the share before reading your data. If the SSH server lacks write synchronization, Moves use the mount. If synchronization fails after upload, Iris stops and keeps the original. On Linux and macOS, Iris verifies downloads for Moves against the data it read from the share. It uses the mount if it cannot open the original over SSH through a temporary hard link. When moving to a share over SSH, Iris reads back the uploaded file over the network while checking it against the original.

- **Linux and macOS:** For regular files on local disks, Iris checks that both paths are on the same filesystem before choosing a direct rename. Moving a regular file to a new name on another disk verifies and saves the copy before sending the original to Trash. Overwrites require a private staging folder. New files on NFS require hard links.
- **Windows:** Confirm each file separately when moving between NTFS and a mapped share. Retained originals use recovery, not Undo. Restore a local original via **Jobs → View Move records**. On the share, rename the `.iris-recovery` file back to its original name.

## Tested environments

Release-package startup checks passed on Ubuntu 24.04 LTS (x86_64), macOS 26.7.3 (Apple Silicon/arm64), and Windows Server 2025 (x64); the general CI suite also ran on Ubuntu 26.04 LTS. macOS 14.0 is the minimum deployment target for this build, but macOS 14 itself was not directly tested.

**Third-party notices:** `THIRD-PARTY-NOTICES.txt` lists linked Rust libraries, bundled fonts and their licenses. Look beside `Iris.exe` on Windows, inside `Iris.app` under `Contents/Resources` on macOS (Finder → Show Package Contents), or under `usr/share/doc/iris` on Linux.

## 日本語

Iris はローカルディスク、ネットワーク共有（SMB/NFS）、読み取り専用の SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV を扱えるファイルマネージャーです。2 ペインとタブでフォルダーを見比べたり、ファイルをフォルダーにドラッグして、ドロップする前にコピーか移動かを確認したりできます。

写真、RAW の埋め込み画像、動画、PDF をプレビューできます。オンライン専用と判定したファイルは自動プレビューの対象外です。Linux では暗号化せずに保存できる設定のとき、ローカルファイルのサムネイルをデスクトップと共有できます。

名前、ファイル情報、GPS の範囲、PDF 本文でサブフォルダーも検索できます。索引は保存せず、結果を順次表示します。PDF 検索は OCR を行わず、抽出できない文字もあります。

**ネイティブのスクリーンリーダー対応はまだありません。**

### ダウンロード

- **macOS 14 以降、Apple Silicon（arm64）のみ:** `Iris-macos.zip`（アプリ）または `Iris-macos.pkg`（インストーラ）。
- **Linux x86_64:** Debian/Ubuntu 向けの `iris_<version>_amd64.deb`、または `Iris-linux-appdir.tar.gz`（AppImage ではなく AppDir アーカイブ）。
- **Windows x64:** `Iris-windows.zip`（ポータブル版）または `Iris-windows-setup.exe`（ユーザー単位のインストーラ）。どちらも Microsoft Visual C++ Redistributable for Visual Studio 2015–2022（x64）が必要です。

インストール前に対応する `.sha256` ファイルと照合してください。署名・公証については末尾の注意事項と導入ガイドをご覧ください。

### 大切なファイルを扱う前に

初めての公開リリースです。**重要なデータはバックアップ**し、まず不要なコピーで操作を試してください。接続先によって利用できる操作が異なります。

- **削除:** パスと完全削除かどうかを確認してください。多数選択した場合、表示は先頭の 5 件のみです。ゴミ箱が使えなくなっても、完全削除に切り替えず停止します。
- **上書き:** 表示中の競合だけに適用されます。残りも上書きするには「以降のすべての競合に適用」をオンにして「すべて上書き」を選びます。ローカルディスクと NFS では元の内容を退避する空き容量が必要です。復旧に失敗した場合は再試行の前にエラーに記載された退避先を確認してください。
- **リンク:** ローカルのシンボリックリンクはリンクとしてコピーできない場合、コピーを拒否します。Linux と macOS ではリンクのドラッグ時に、リンク先ではなくリンク自体があるディスクを基にコピーか移動かを決めます。フォルダーの統合や上書きでは転送先のリンクをたどりません。
- **S3:** 標準の AWS エンドポイントでの移動には null 以外のバージョン ID が必要で、元に戻せません。独自の接続先で新規ファイルを作成するには条件付き書き込みへの対応確認が必要です。

#### 転送と復旧

ローカルへの書き込み中に受信データが申告サイズを超えると、受信終了を待たずに書き込みを中止します。転送終了時に両ペインで該当フォルダーの表示を更新します。進捗は「ジョブ」で確認できます。「完了処理中…」では、読み取りが終わってもコピーの保存や照合が続いていることがあります。読み取りや転送は安全に中断できる時点で一時停止します。移動中は照合が終わっても、再開するまで元ファイルの削除を待ちます。Linux と macOS では移動先のコピーの保存中や元ファイルをゴミ箱に入れる前にコピーの変更を検出すると、元ファイルを残します。キャンセルしても転送済みのファイルは残ります。移動が中断した場合は再試行の前に**移動元と移動先の両方を確認**してください。

再起動後はドライブやアカウントに再接続し（Windows では同じドライブ文字）、「ジョブ」で「再開」を選びます。元に戻せるのは再開後の転送分だけです。「元に戻す」「やり直す」は 1 回ずつ完了を待ってください。Linux でコピーを元に戻すには、同じファイルシステム上に自分が所有するゴミ箱が必要です。

SFTP セッションまたは SSH 接続が切れたら SFTP 接続先を再選択して再接続できます。接続の待ち時間は 30 秒です。SFTP でファイル全体を読み込むときは複数のブロックを並行して要求できます。マウントした SMB/NFS 共有では、**両方のパスが同じファイルを指し、変更が双方向に反映される場合に限り** SSH 転送を有効にしてください。条件を満たすコピーや移動は双方向に SFTP を使います。アップロードでは原本を読み込む前に、共有上の一時ファイルが SSH からも見えることを確認します。SSH サーバーが書き込みの同期に対応しない場合、共有への移動にはマウントを使います。転送後の同期に失敗した場合は移動を中止し、原本を残します。Linux と macOS では共有から移動する際、保存したファイルを共有から読み取ったデータと照合します。一時ハードリンクを SSH から開けない場合はマウントを使います。SSH 経由で共有へ移動するときは、転送したファイルをネットワーク経由で読み戻しながら元ファイルと照合します。

- **Linux・macOS:** ローカルディスク上の通常ファイルは、同一ファイルシステム上と確認できた場合に直接の名前変更を選びます。通常ファイルを別のディスクの新しい名前に移動する場合は、コピーを照合・保存してから原本をゴミ箱に移します。上書きには非公開の作業フォルダー、NFS での新規作成にはハードリンクが必要です。
- **Windows:** NTFS と共有ドライブの間で移動するときはファイルごとに確認します。保持した原本は「元に戻す」ではなく、ローカルなら「ジョブ」→「移動記録を表示」から復元します。共有上では `.iris-recovery` の付いたファイルを元の名前に戻してください。

### テスト済み環境

リリース用パッケージの起動チェックは Ubuntu 24.04 LTS（x86_64）、macOS 26.7.3（Apple Silicon／arm64）、Windows Server 2025（x64）で成功しました。通常の CI テストは Ubuntu 26.04 LTS でも実行しました。macOS 14.0 はこのビルドの最低デプロイメント対象ですが、macOS 14 自体では直接実行確認していません。

**ライセンス情報:** `THIRD-PARTY-NOTICES.txt` にリンクした Rust ライブラリと同梱フォントのライセンスを記載しています。Windows では `Iris.exe` と同じフォルダー、macOS では Finder で `Iris.app` の「パッケージの内容を表示」を選んだ先の `Contents/Resources`、Linux では `usr/share/doc/iris` にあります。
