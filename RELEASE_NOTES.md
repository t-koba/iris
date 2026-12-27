# Iris — first public release

Iris is a cross-platform file manager for local disks, network shares (SMB/NFS), read-only SFTP, S3, pCloud, Google Drive, OneDrive and HTTPS WebDAV. Iris uses less memory and batches cache writes when opening or refreshing large folders. Refresh detects changes between files and folders even when size and modification time are unchanged. Size and date filters find matches even when details arrive after filenames. You can sort Google Drive and pCloud files and folders by creation or modification date and filter by modification date. Batch rename looks up missing modification dates instead of substituting today’s date. A failed remote lookup no longer holds up later batches of file details. Late updates cannot overwrite a refreshed listing or another tab. Compare folders in two panes and drag tabs to reorder them. Drag files over a folder to see whether dropping them will copy or move them. Scrollbar drags and touch swipes scroll only the intended pane without opening files. In list and grid views, Iris checks disks and resolves dropped paths in the background. Iris keeps the original selection if the list reorders. When dropping from another app, you can release Ctrl (Option on macOS) immediately after the drop without changing Copy to Move.

Preview photos, videos, PDFs and the images embedded in RAW files. Iris runs video and PDF previews and native image fallback decoders in separate processes so a decoder crash or a failure to start the preview process won’t close the file manager. After a crash, Iris skips repeat decoding of the same local file or the same remote revision read in ranges until it changes or you restart Iris. This also applies to local timeouts. When video or PDF decoding is disabled, Iris skips the download for that decoder. Selected images, videos and PDFs appear before extra Properties details finish loading. Text previews show up to 2,000 characters. Properties counts lines and characters only for complete UTF-8 files up to 32 KiB. Iris skips queued previews if a different location now serves the same path. Remote RAW previews no longer block other tasks while waiting for data. Moving on cancels pending image metadata reads and thumbnail requests. Images that need to be read entirely into memory may not preview if they exceed your memory budget. Iris skips automatic previews for files marked online-only. On Linux, Iris can share local thumbnails with the desktop if you allow unencrypted caching.

Search subfolders by name, file details, GPS area or PDF text. Results appear as Iris scans, without a saved index. PDF search can miss text and doesn’t perform OCR.

**Native screen-reader support is not available yet.**

## Downloads

- **macOS 14 or later, Apple Silicon (arm64) only:** `Iris-macos.zip` (app) or `Iris-macos.pkg` (installer). Both include FFmpeg; no Homebrew installation is needed.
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

**If a move stops, check both locations before retrying.** Cancel leaves completed files in place. Temporary files may take a moment to disappear. Iris refreshes affected folders in both panes.

- **Jobs:** “Finishing…” means Iris may still be saving or checking the copy. Pause takes effect at a safe checkpoint. When copying in chunks to disk, Iris checks for a resized temporary file and for cancellation before publishing the copy. A paused move waits for Resume before removing the original.
- **After restarting:** Iris loads job summaries in the background and reads file details when you resume. Reconnect the drive or account (same drive letter on Windows), then choose **Jobs → Resume**. Undo covers only files transferred after resuming. Iris checks files in the background before Undo or Redo. Wait for Undo or Redo to finish before repeating it.
- **Linux and macOS:** When moving a regular file to a new name on another disk, Iris saves and verifies the copy before sending the original to Trash. It keeps the original if it detects a change to the copy. On mounts that support local Trash, you can undo new copies in either direction with or without SSH. Iris checks temporary read permissions and limits access if the destination group differs. Overwrites need a private staging folder. New files on NFS require hard links. On Linux, moving files between disks and undoing copies require a user-owned Trash on the same filesystem. Iris tries a private Trash at the volume root if the shared Trash is unavailable.
- **Windows:** Iris lists drives without launching WMIC or PowerShell and assigns a specific free drive letter when connecting to a share. Confirm each file separately when moving between NTFS and a mapped share. Use recovery, not Undo: restore local originals via **Jobs → View Move records**. On the share, rename the `.iris-recovery` file back to its original name.

### SFTP and mounted shares

Direct SFTP browsing is read-only. Downloads group small network reads into larger disk writes. Completed downloads release their server slot before the next file opens. When a server omits file types, Iris checks entries in parallel. Unsupported checks or server limits leave the type unknown rather than hiding the folder listing. After a disconnect or an SFTP request timeout, select the location again. Connection setup times out after 30 seconds.

At launch and in Places, Iris skips paths it cannot represent exactly rather than opening a similarly named folder. On macOS, Iris reads the system mount table without opening each share at startup and skips potentially truncated mount paths. On Linux, a non-UTF-8 mount name no longer hides other volumes or blocks their previews and Trash. SSH suggestions and share discovery preserve spaces in share and export names. For mounted SMB/NFS shares, **enable SSH transfers only if both paths refer to the same files and changes are visible in both directions**. Eligible copies and moves use SFTP in either direction. After a request times out, later files in that job use the mount for that connection. A failed save keeps the previous SSH login and credential together. Editing notes while the keyring is locked preserves the saved passphrase. Re-enter your password or key passphrase after changing the server, port, user, authentication method or key file. If multiple enabled mappings share the most specific mount path, Iris uses the mount rather than guessing which server to use. Iris checks the temporary upload file through both paths before sending your data.

Moves may take longer than copies because Iris verifies the data and waits for it to be saved. On Linux and macOS, moves to a share can verify received ranges while the upload finishes, even on servers that allow only one SFTP channel. Reading the file back can double network traffic. If the SSH server lacks write synchronization, Iris uses the mount instead. If synchronization fails after upload, Iris keeps the original. On Linux, Iris starts saving large files to disk while moving them from a share. Moving from a share uses the mount if SSH can’t open a temporary hard link to the original. On Linux and macOS, canceling during SSH setup lets Iris clean up this link in the background.

## Tested environments

Release-package startup checks passed on Ubuntu 24.04 LTS (x86_64), macOS 26.7.3 (Apple Silicon/arm64), and Windows Server 2025 (x64); the general CI suite also ran on Ubuntu 26.04 LTS. macOS 14.0 is the minimum deployment target for this build, but macOS 14 itself was not directly tested.

**Third-party notices:** `THIRD-PARTY-NOTICES.txt` lists linked Rust libraries, bundled fonts and their licenses. Packaging retries temporary license download failures and stops if notices cannot be verified. Look beside `Iris.exe` on Windows, inside `Iris.app` under `Contents/Resources` on macOS (Finder → Show Package Contents), or under `usr/share/doc/iris` on Linux.

## 日本語

Iris はローカルディスク、ネットワーク共有（SMB/NFS）、読み取り専用の SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV を扱えるファイルマネージャーです。大きなフォルダーを開くときや再読み込みするときにキャッシュへの書き込みをまとめ、メモリ使用量を抑えます。サイズや更新日時が同じでもファイルとフォルダーの入れ替わりを反映します。Google Drive と pCloud でも作成日時・更新日時での並べ替えや更新日時での絞り込みができます。一括リネームでは、未取得の更新日時を今日の日付で置き換えずに取得します。リモートの項目情報の取得に失敗しても、後続の項目の処理を続けます。ファイル名より後に取得したサイズや日時も絞り込みに反映し、再読み込み後や別のタブの一覧を古い情報で上書きしません。2 ペインでフォルダーを見比べ、タブをドラッグして並べ替えられます。ファイルをフォルダーにドラッグするとコピーか移動かを確認できます。スクロールバーのドラッグやスワイプで、項目を開かずに操作中のペインだけをスクロールできます。リスト表示でもグリッド表示でもドラッグ中のディスク判定やドロップした項目の確認はバックグラウンドで行います。一覧の順序が変わってもドラッグ対象は変わりません。他のアプリからドロップした直後に Ctrl（macOS は Option）を離してもコピーが移動に変わりません。

写真、動画、PDF、RAW ファイルの埋め込み画像をプレビューできます。動画・PDF のプレビュー処理や静止画の補助デコーダーは別プロセスで行うため、デコーダーの異常終了やプレビュー用プロセスの起動失敗で Iris が閉じることはありません。異常終了後は、ローカルファイルや範囲読み取りで版を識別できるリモートファイルが変わるか Iris を再起動するまで、再処理をスキップします。ローカルではタイムアウト時も同様です。動画や PDF のデコーダーが無効な場合は、デコードのためにファイルをダウンロードしません。選択した画像、動画、PDFはプロパティの詳細より先に表示されます。テキストは最大 2,000 文字を表示します。プロパティの行数と文字数は 32 KiB 以下の UTF-8 ファイルを最後まで読めた場合だけ表示します。同じパスの接続先が変わると、待機中のプレビューをスキップします。リモートの RAW プレビューがデータを待つ間も他の処理を進め、選択を変えると不要になったリモート画像の情報取得を中止します。スクロールでキャンセルしたサムネイル処理は新しい要求を妨げません。全体をメモリに読み込む必要がある画像は、メモリ予算を超えるとプレビューできない場合があります。オンライン専用と判定したファイルは自動プレビューの対象外です。Linux では暗号化せずに保存できる設定のとき、ローカルファイルのサムネイルをデスクトップと共有できます。

名前、ファイル情報、GPS の範囲、PDF 本文でサブフォルダーも検索できます。索引は保存せず、結果を順次表示します。PDF 検索は OCR を行わず、抽出できない文字もあります。

**ネイティブのスクリーンリーダー対応はまだありません。**

### ダウンロード

- **macOS 14 以降、Apple Silicon（arm64）のみ:** `Iris-macos.zip`（アプリ）または `Iris-macos.pkg`（インストーラ）。どちらも FFmpeg を同梱しており、Homebrew は不要です。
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

**移動が中断したら、再試行の前に移動元と移動先の両方を確認してください。** キャンセルしても転送済みのファイルは残ります。一時ファイルの削除には時間がかかる場合があります。転送終了時には両ペインで該当フォルダーの表示を更新します。

- **ジョブ:** 「完了処理中…」ではコピーの保存や照合が続いていることがあります。一時停止は安全に中断できる時点で有効になります。ディスクへの分割コピーでは、保存先に反映する前に一時ファイルのサイズ変更とキャンセルの有無を確認します。移動を一時停止した場合は再開するまで元ファイルを削除しません。
- **再起動後:** ジョブの概要をバックグラウンドで読み込み、再開時にファイルの詳細を確認します。ドライブやアカウントに再接続し（Windows では同じドライブ文字）、「ジョブ」で「再開」を選びます。元に戻せるのは再開後の転送分だけです。「元に戻す」「やり直す」の前にファイルをバックグラウンドで確認します。前の操作が終わってから実行してください。
- **Linux・macOS:** 通常ファイルを別のディスクの新しい名前に移動するときは、コピーを保存・照合してから原本をゴミ箱に移します。コピーの変更を検出すると原本を残します。ローカルのゴミ箱を使えるマウントでは SSH の有無にかかわらず、どちら向きの新規コピーも元に戻せます。一時ファイルの読み取り権限を確認し、移動先のグループが異なる場合はアクセスを制限します。上書きには非公開の作業フォルダー、NFS での新規作成にはハードリンクが必要です。Linux ではディスク間のファイル移動やコピーの取り消しに同じファイルシステム上の自分専用のゴミ箱が必要です。共有ゴミ箱が使えない場合はボリューム直下の個人用ゴミ箱を試します。
- **Windows:** WMIC や PowerShell を起動せずにドライブを一覧表示し、共有への接続時には空きドライブ文字を指定します。NTFS と共有ドライブの間で移動するときはファイルごとに確認します。保持した原本は「元に戻す」ではなく、ローカルなら「ジョブ」→「移動記録を表示」から復元します。共有上では `.iris-recovery` の付いたファイルを元の名前に戻してください。

#### SFTP とマウントした共有

SFTP への直接接続は読み取り専用です。ダウンロード時はネットワークから受け取った小さなデータをまとめてディスクに書き込みます。ダウンロード完了時には次のファイルを開く前にサーバー側のハンドルを解放します。サーバーがファイルの種類を返さない場合、複数の項目を並行して調べます。確認操作が未対応の場合やサーバーの上限に達した場合も、種類を未確定のまま一覧を表示します。切断された場合やSFTP の要求がタイムアウトした場合は、接続先を選び直してください。接続の待ち時間は 30 秒です。

起動時と「場所」では、正確に表せないパスを除外し、似た名前の別のフォルダーを開きません。macOS では起動時に各共有を開かずにシステムのマウント一覧を読み取り、切り詰められた可能性のあるパスは除外します。Linux では UTF-8 で表せないマウント名があっても、他のボリュームの表示やプレビュー、ゴミ箱への移動が可能です。SSH 設定の候補と共有の検索で、共有名やエクスポート名の空白を保持します。マウントした SMB/NFS 共有では、**両方のパスが同じファイルを指し、変更が双方向に反映される場合に限り** SSH 転送を有効にしてください。条件を満たすコピーや移動は双方向に SFTP を使います。要求がタイムアウトした場合、そのジョブの同じ接続先への以降の転送にはマウントを使います。保存が失敗した場合は以前の SSH 接続先と認証情報が維持されます。キーリングのロック中にメモを編集しても保存済みのパスフレーズは消えません。サーバー・ポート・ユーザー・認証方式・鍵ファイルを変更した場合はパスワードや鍵のパスフレーズを再入力してください。最も深いパスで複数の有効なマッピングが一致した場合は、接続先を推測せずマウントを使います。アップロード前に両方のパスから一時ファイルを確認します。

移動ではデータを照合して保存完了を待つため、コピーより時間がかかることがあります。Linux と macOS では共有への移動時に、SFTP チャネルが 1 つしか使えないサーバーでも、アップロードしながら受信済みの範囲を照合できます。読み戻しで通信量が 2 倍になる場合があります。SSH サーバーが書き込みの同期に対応しない場合はマウントを使い、転送後の同期に失敗した場合は原本を残します。Linux では共有から大きなファイルを移動する際、転送中にディスクへの書き出しを始めます。共有からの移動で原本への一時ハードリンクを SSH から開けない場合はマウントを使います。Linux と macOS では SSH 接続処理中にキャンセルすると、このリンクをバックグラウンドで削除します。

### テスト済み環境

リリース用パッケージの起動チェックは Ubuntu 24.04 LTS（x86_64）、macOS 26.7.3（Apple Silicon／arm64）、Windows Server 2025（x64）で成功しました。通常の CI テストは Ubuntu 26.04 LTS でも実行しました。macOS 14.0 はこのビルドの最低デプロイメント対象ですが、macOS 14 自体では直接実行確認していません。

**ライセンス情報:** `THIRD-PARTY-NOTICES.txt` にリンクした Rust ライブラリと同梱フォントのライセンスを記載しています。パッケージ作成時は一時的な取得エラーを再試行し、ライセンス情報を検証できなければ作成を中止します。Windows では `Iris.exe` と同じフォルダー、macOS では Finder で `Iris.app` の「パッケージの内容を表示」を選んだ先の `Contents/Resources`、Linux では `usr/share/doc/iris` にあります。
