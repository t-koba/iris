# Iris — first public release

Iris is a cross-platform file manager for local disks, network shares (SMB/NFS), read-only SFTP, S3, pCloud, Google Drive, OneDrive and HTTPS WebDAV. Use two panes and tabs to compare folders, or drag files onto a folder to copy or move them.

Preview photos, embedded RAW images, videos and PDFs even without a working thumbnail cache. Changing the selection cancels the previous preview request. With a cached thumbnail, Iris only reopens a video to check its duration when Properties is visible. Iris reads photo dimensions and EXIF from the same open file. Automatic previews skip named pipes and files flagged as online-only. On Linux, Iris can reuse and save desktop thumbnails for local files when the cache policy allows unencrypted storage.

Search subfolders by name, file details, GPS area or PDF text. Results appear as Iris scans, without a saved index or a change of keyboard focus. PDF search finds parts of words but doesn’t perform OCR and may miss text.

Select a folder to count its direct children. For multiple selections, the status bar and Properties total files only, and only when every file size is known. **Native screen-reader support is not available yet.**

## Downloads

- **macOS 14 or later, Apple Silicon (arm64) only:** `Iris-macos.zip` (app) or `Iris-macos.pkg` (installer).
- **Linux x86_64:** `iris_<version>_amd64.deb` for Debian/Ubuntu, or `Iris-linux-appdir.tar.gz` (an AppDir archive, not an AppImage); tested on Ubuntu 24.04 LTS x86_64.
- **Windows x64:** `Iris-windows.zip` (portable) or `Iris-windows-setup.exe` (per-user installer). Both require Microsoft's Visual C++ Redistributable for Visual Studio 2015–2022 (x64).

Verify the matching `.sha256` file before installation. Read the OS warnings at the end of this page before opening the download.

## Before using it with important files

This is Iris's first public release. **Keep backups of irreplaceable data** and try operations on disposable copies first. Available operations vary by connection.

- **Deletion:** Check the paths and whether deletion is permanent before confirming. If Trash becomes unavailable, Iris stops rather than deleting permanently. For large selections Iris previews only the first five paths.
- **Moves:** On Windows, Iris checks in the background whether it can retain the original. Iris tells you when Undo is unavailable and where to find retained originals on Windows. For copy-then-delete moves, Iris checks the destination before deleting the source. S3 moves cannot be undone and require a non-null version ID on standard AWS endpoints.
- **Overwrites:** Overwrite applies only to the conflict shown. To overwrite all remaining files with name conflicts in this transfer, select **Apply to all remaining conflicts**, then **Overwrite all**. If another file takes a free name while Iris stages a local copy, Iris leaves that file untouched, even with Overwrite all. When preserving a copied file’s modification time on disk, Iris checks that the file has not been replaced. Size and time are compared independently. Missing sizes no longer appear as zero. Allow extra space for the previous contents on local disks and NFS. On Linux and macOS, overwrites need a private staging folder. On Unix NFS mounts, copying to a new name requires hard links; Iris refuses renames it cannot protect. Custom S3 endpoints need confirmed conditional writes for new files. If recovery fails, check the backup location in the error before retrying.
- **Links:** Iris copies local symbolic links as links or refuses them rather than uploading their targets. Folder merges and overwrites do not follow local destination links. On macOS, restoring from Trash leaves any new entry at the original path untouched, even a broken link.
- **Interrupted transfers:** Retry, Skip and Abort stay available until you choose and apply only to the error notification you clicked. Local file copies check for cancellation before installing a staged file. You can still undo reversible transfers that finished before or just as you canceled. Iris no longer scans entire folders to calculate sizes before saving a job. You can pause or cancel during preparation and cancel a paused job without resuming it. Resume rechecks pending conflicts. Skipping conflicts no longer checks each free name twice on WebDAV. Jobs shows bytes and speed from the first file. Once all known bytes have been read, “Finishing…” means the job is still running. After restarting, reconnect the drive or account (same drive letter on Windows), then choose **Resume** in **Jobs**. Undo covers only files transferred after resuming. Wait for each Undo or Redo to finish. On Linux, undoing a file copy requires a user-owned Trash on the same filesystem.
- **Mounted shares:** SFTP transfers respect server-advertised read and write limits, support binary file identifiers, overlap network requests with disk access and prefer AES-256-GCM when hardware acceleration is available. With or without SSH, canceling a copy before installation discards the staged file. Iris checks SSH uploads through both SSH and the mount. Enable this only if the SSH folder points to the same files. If login fails or the opened file’s size or timestamp differs, Iris copies through the mount. On Linux and macOS, moving a file to a new name on another disk preserves ordinary execute permissions, verifies and syncs the staged file, then sends the original to Trash. Iris compares uploaded data directly with the original as it reads it back over SSH. For downloads, Iris can use a temporary hard link and check the saved file against the incoming data with BLAKE3, avoiding a second transfer. On Linux, Iris can write data to disk while checking it. Iris checks file identity before moving a search result or undoing a move, even if size and modification time match. Canceling before publication leaves the original in place. If a move stops after installation, check both locations. Iris clears cached file information for both paths after attempting to move the original. On Windows, moves from NTFS to a supported mapped share drive can use SFTP. Files on the same mapping can share a connection, but you confirm each separately. Cancel stops the remaining moves. Recover that original in Jobs. Upload verification and moves back can use SSH when the share supports temporary hard links. Whether SSH or the mounted drive supplies the data, Iris keeps the share original with `.iris-recovery` added to its name. To restore it, rename it back on the share. Canceling before the upload is handed off for installation discards the staged file.

## Tested environments

Release-package startup checks passed on Ubuntu 24.04 LTS (x86_64), macOS 26.7.3 (Apple Silicon/arm64), and Windows Server 2025 (x64); the general CI suite also ran on Ubuntu 26.04 LTS. macOS 14.0 is the minimum deployment target for this build, but macOS 14 itself was not directly tested.

**Third-party notices:** `THIRD-PARTY-NOTICES.txt` lists linked Rust libraries, bundled fonts and their licenses. Look beside `Iris.exe` on Windows, inside `Iris.app` under `Contents/Resources` on macOS (Finder → Show Package Contents), or under `usr/share/doc/iris` on Linux.

## 日本語

Iris はローカルディスク、ネットワーク共有（SMB/NFS）、読み取り専用の SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV を扱えるファイルマネージャーです。2 ペインとタブでフォルダーを見比べたり、ファイルをフォルダーにドラッグしてコピーや移動をしたりできます。

サムネイルキャッシュが使えなくても、写真、RAW の埋め込み画像、動画、PDF を表示できます。選択を変えると前のプレビュー要求をキャンセルします。動画のサムネイルがあれば、再生時間を調べるために動画を開き直すのはプロパティ表示時だけです。写真の寸法と EXIF は同じファイルを開いたまま読み取ります。名前付きパイプやオンライン専用と判定したファイルは自動プレビューの対象外です。Linux では、暗号化せずに保存できる設定のとき、ローカルファイルのサムネイルをデスクトップと共有できます。

名前、ファイル情報、GPS の範囲、PDF 本文でサブフォルダーも検索できます。索引は保存せず、キーボードのフォーカスを保ちながら結果を順次表示します。PDF 本文は単語の一部でも検索できますが、OCR は行わず、抽出できない文字もあります。

フォルダーを選ぶと直下の項目数を表示します。複数選択時はすべてのファイルのサイズが分かる場合のみ、フォルダーを除いた合計をステータスバーとプロパティに表示します。**ネイティブのスクリーンリーダー対応はまだありません。**

### ダウンロード

- **macOS 14 以降、Apple Silicon（arm64）のみ:** `Iris-macos.zip`（アプリ）または `Iris-macos.pkg`（インストーラ）。
- **Linux x86_64:** Debian/Ubuntu 向けの `iris_<version>_amd64.deb`、または `Iris-linux-appdir.tar.gz`（AppImage ではなく AppDir アーカイブ）。
- **Windows x64:** `Iris-windows.zip`（ポータブル版）または `Iris-windows-setup.exe`（ユーザー単位のインストーラ）。どちらも Microsoft Visual C++ Redistributable for Visual Studio 2015–2022（x64）が必要です。

インストール前に対応する `.sha256` ファイルと照合してください。署名・公証については末尾の注意事項と導入ガイドをご覧ください。

### 大切なファイルを扱う前に

初めての公開リリースです。**重要なデータはバックアップ**し、まず不要なコピーで操作を試してください。接続先によって利用できる操作が異なります。

- **削除:** 確認画面でパスと完全削除かどうかを確認してください。ゴミ箱が利用できなくなっても、完全削除に切り替えず停止します。多数選択した場合、表示されるパスは先頭の 5 件のみです。
- **移動:** Windows では移動の確認画面を開く前に、原本を保持できるかどうかをバックグラウンドで調べます。取り消せない移動や Windows で保持した原本の復元方法を完了時にお知らせします。 コピー後に元を削除する場合、削除前にコピー先を検証します。S3 の移動は元に戻せません。標準 AWS エンドポイントでは null ではないバージョン ID が必要です。
- **上書き:** 上書きは表示中の競合だけに適用されます。同じ転送で以降の競合も上書きするには、「以降のすべての競合に適用」をオンにしてから「すべて上書き」を選びます。ローカルコピーの準備中に空いていた名前に別のファイルが作られると、「すべて上書き」でもそのファイルを保護します。ディスクへのコピー後に更新日時を引き継ぐ際は、別のファイルに置き換わっていないか確認します。サイズと更新日時を別々に比較し、サイズが不明なときは 0 と表示しません。Linux・macOS の NFS で新規コピーにはハードリンクが必要で、上書きを防げない名前変更は行いません。カスタム S3 で新規作成するには条件付き書き込みの対応確認が必要です。ローカルディスクと NFS では元の内容を保存する空き容量が必要です。Linux と macOS では所有者専用の一時フォルダーも必要です。復元に失敗したら、再試行前にエラーに表示されたバックアップ先を確認してください。
- **リンク:** ローカルのシンボリックリンクはリンクとしてコピーできない場合、リンク先をアップロードせずエラーにします。フォルダーの統合や上書きでは転送先のローカルリンクをたどりません。macOS ではゴミ箱から戻す際、元の場所に同名の項目があれば、リンク切れでも置き換えません。
- **中断した転送:** 再試行・スキップ・中止は選択するまで表示され、古い通知の操作が次のエラーに適用されることはありません。ローカルコピーでも一時ファイルの確定前にキャンセルを確認します。キャンセルと同時に完了した分も含め、取り消し可能な転送は元に戻せます。ジョブの保存前にフォルダー全体のサイズを調べる待ち時間がなくなりました。準備中でも一時停止やキャンセルができ、一時停止中のジョブも再開せずにキャンセルできます。再開時には未解決の競合を再確認します。WebDAV で競合をスキップするとき、空いている名前を二重に確認しません。最初のファイルの転送中からジョブに転送量と速度を表示します。全バイトの読み取り後も「完了処理中…」の間はジョブが続いています。再起動後、ドライブやアカウントに再接続し（Windows では元のドライブ文字を使用）、ジョブから再開してください。元に戻せるのは再開後に転送したファイルだけです。取り消しややり直しは完了を待ってから次の操作を行ってください。Linux でファイルのコピーを取り消すには同じファイルシステム上に本人専用のゴミ箱が必要です。
- **マウントした共有:** SFTP 転送はサーバーが通知する読み書きのサイズ上限を守り、バイナリのファイル識別子にも対応します。通信とディスク処理を並行し、ハードウェア支援がある場合は AES-256-GCM を優先します。SSH の有無にかかわらず、コピーの確定前にキャンセルすると一時ファイルを破棄します。SSH アップロード時は一時ファイルを SSH とマウントの両方で確認します。SSH 側が同じファイルを指す場合のみ有効にしてください。ログイン失敗時や開いたファイルのサイズ・更新日時が異なる場合はマウント経由でコピーします。Linux と macOS で別のディスクの新しい名前へ移動するときは通常の実行権限を保持し、全内容を照合し、保存先を同期してから元ファイルをゴミ箱へ移します。アップロード後は SSH で読み戻しながら元ファイルと直接照合します。一時ハードリンクが使える場合は、受信データと保存したファイルを BLAKE3 で照合し、共有からの二重転送を省きます。Linux ではダウンロードした内容の照合とディスクへの書き戻しを並行できます。検索結果の移動や移動の取り消しでは、サイズと更新日時が同じでも別のファイルに置き換わっていないか確認します。公開前にキャンセルすると元ファイルはそのまま残ります。コピーの確定後に移動が中断した場合は両方の場所を確認してください。原本の移動を試みた後は両方のファイル情報のキャッシュを消去します。Windows では NTFS から対応する共有ドライブへの移動にも SFTP を利用できます。同じマッピングの接続を再利用できます。1 件ずつ確認し、キャンセルすると残りの移動を中止します。ネットワークパスを確認してください。保持した原本は「ジョブ」から復元できます。共有で一時ハードリンクを作れるときは、アップロードの照合と逆方向の移動にも SSH を利用できます。SSH 経由でも共有ドライブ経由でも、共有上の原本の末尾に `.iris-recovery` を付けて残します。復元するには共有上で元の名前に戻してください。アップロードの確定処理に入る前にキャンセルすると、一時ファイルを破棄します。

### テスト済み環境

リリース用パッケージの起動チェックは Ubuntu 24.04 LTS（x86_64）、macOS 26.7.3（Apple Silicon／arm64）、Windows Server 2025（x64）で成功しました。通常の CI テストは Ubuntu 26.04 LTS でも実行しました。macOS 14.0 はこのビルドの最低デプロイメント対象ですが、macOS 14 自体では直接実行確認していません。

**ライセンス情報:** `THIRD-PARTY-NOTICES.txt` にリンクした Rust ライブラリと同梱フォントのライセンスを記載しています。Windows では `Iris.exe` と同じフォルダー、macOS では Finder で `Iris.app` の「パッケージの内容を表示」を選んだ先の `Contents/Resources`、Linux では `usr/share/doc/iris` にあります。
