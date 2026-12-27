# Iris — first public release

Iris is a cross-platform file manager for local disks, SMB/NFS shares, read-only SFTP, S3, pCloud, Google Drive, OneDrive and HTTPS WebDAV.

- **Browse** two folders side by side. Leaving a folder stops Iris from loading more pages. Overlapping pages no longer show the same remote item twice. Drag tabs to reorder them or drag files over a folder to see whether dropping will copy or move them.
- **Organize** large folders as details load. For native SMB connections, local folders on macOS and Windows, and OneDrive folders, Iris uses sizes and dates returned with folder listings instead of requesting them again for each file. Size and date filters update as details arrive, without rebuilding the list for batches that stay hidden. Sort by creation or modification date on Google Drive and pCloud. Batch rename checks for missing modification dates instead of using today’s date.
- **Preview** photos, embedded RAW images, videos, PDFs and text (up to 2,000 characters). Scrolling schedules thumbnails for the visible area and nearby rows without searching the whole folder for each image. Iris skips automatic previews for online-only files. While a remote preview loads, thumbnail downloads on that account slow down so the selected file opens first. Large images may exceed your memory budget.
- **Search** subfolders by name, file details, GPS area or PDF text without a saved index. PDF search can miss text and doesn’t perform OCR.
- **Appearance:** choose System, Light or Dark in Settings. On Linux, System uses the dark theme; choose Light or Dark to override it.

Video and PDF previews, including duration and page counts, and native image fallback decoding run in separate processes. If a decoder crashes, Iris won’t retry that preview until the file changes or you restart Iris. This applies to local files and to remote files read in ranges when Iris can identify their revision. On Linux, desktop thumbnail sharing requires unencrypted caching.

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

**If a move stops, check both locations before retrying.** Cancel leaves completed files in place. “Finishing…” can include saving and verifying the copy. Pause takes effect at a safe checkpoint.

- **Resume:** After restarting, reconnect the drive or account (same drive letter on Windows) and choose **Jobs → Resume**. Undo covers only files transferred after resuming. Let Undo or Redo finish before repeating it.
- **Linux and macOS:** For regular files moved across disks to a new name, Iris verifies the copy before sending the original to Trash. New copies on mounts with local Trash can be undone with or without SSH. Overwrites need private staging; new NFS files require hard links. Linux requires a user-owned Trash on the same filesystem for cross-disk moves and undoing copies.
- **Windows:** Confirm each file separately when moving between NTFS and a mapped share. Use recovery, not Undo: restore local originals via **Jobs → View Move records**. On the share, rename the `.iris-recovery` file back to its original name.

### SFTP and mounted shares

**Direct SFTP is read-only.** If a connection drops or a request times out, select the location again. Connection setup times out after 30 seconds. Some servers leave file types unknown.

**Mounted SMB/NFS:** Enable SSH transfers only if both paths refer to the same files and changes are visible in both directions. Eligible copies and moves use SFTP in either direction. When copying from a share, Iris checks size and modification time, not contents. For uploads, it checks the temporary file through both paths first. On Linux and macOS, Iris can verify uploads during a move. For large mapped-share move uploads, Iris hashes the pinned source while sending it and compares that digest with a full readback from the same private stage, avoiding a second source read. When the server allows it, a second SFTP channel reads back acknowledged ranges in parallel while the mount flushes confirmed data; Iris still waits for final server synchronization and verification. On Linux, Iris starts writing downloaded data to disk during the move so the last writes can run alongside verification. Waiting for the destination to save the file can make a move slower than a copy.

- Verification can double network traffic on moves. If saving fails after upload, Iris keeps the original.
- Iris uses the mount if multiple mappings match equally well, a required hard link is inaccessible or the server lacks required write synchronization. After a request timeout, later files in that job use the mount for that connection.
- Re-enter your password or key passphrase after changing the server, port, user, authentication method or key file.

## Tested environments

Release-package startup checks passed on Ubuntu 24.04 LTS (x86_64), macOS 26.7.3 (Apple Silicon/arm64), and Windows Server 2025 (x64); the general CI suite also ran on Ubuntu 26.04 LTS. macOS 14.0 is the minimum deployment target for this build, but macOS 14 itself was not directly tested.

**Third-party notices:** `THIRD-PARTY-NOTICES.txt` lists linked Rust libraries, bundled fonts and their licenses. Look beside `Iris.exe` on Windows, inside `Iris.app` under `Contents/Resources` on macOS (Finder → Show Package Contents), or under `usr/share/doc/iris` on Linux.

## 日本語

Iris はローカルディスク、SMB/NFS 共有、読み取り専用の SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV を扱えるファイルマネージャーです。

- **閲覧:** 別のフォルダーに移ると、前の一覧の読み込みを中止します。リモートの一覧でページが重なっても同じ項目を二重に表示しません。2 つのフォルダーを並べて表示し、タブをドラッグして並べ替えられます。ファイルをフォルダーの上にドラッグすると、コピーか移動かを確認できます。
- **整理:** SMB 接続、macOS と Windows のローカルフォルダー、OneDrive フォルダーでは、一覧と一緒に取得できたサイズや日時をファイルごとに問い合わせ直しません。サイズや日時が判明すると絞り込み結果が更新され、条件に合わない項目だけなら一覧を作り直しません。Google Drive と pCloud では作成日時や更新日時で並べ替えられます。一括リネームでは不明な更新日時を今日の日付で代用せず、取得してからプレビューします。
- **プレビュー:** 写真、RAW の埋め込み画像、動画、PDF、テキスト（先頭 2,000 文字まで）を表示できます。スクロール時は画像ごとにフォルダー全体を探さず、表示範囲とその周辺のサムネイルを優先します。オンライン専用のファイルは自動プレビューしません。リモートのプレビューを読み込んでいる間は、そのアカウントのサムネイル取得を抑えて、選択したファイルを先に開きます。大きな画像はメモリの上限を超えると表示できない場合があります。
- **検索:** インデックスを保存せず、名前、ファイル情報、GPS の範囲、PDF 本文でサブフォルダーを検索します。PDF の文字を検出できない場合があります。OCR は行いません。
- **外観:** 設定で「システム」「ライト」「ダーク」を選べます。Linux では「システム」はダークテーマになります。ライトまたはダークを選ぶと上書きできます。

動画・PDF のプレビュー（再生時間・ページ数の取得を含む）と静止画の補助デコードは別プロセスで実行します。異常終了した場合、同じローカルファイルや範囲読み取りで版を識別できるリモートファイルは、変更されるか Iris を再起動するまで再処理しません。Linux でデスクトップとサムネイルを共有するには暗号化しないキャッシュが必要です。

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

**移動が止まったら、再試行の前に移動元と移動先を確認してください。** キャンセルしても転送済みのファイルは残ります。「完了処理中…」には保存や照合の時間も含まれます。一時停止は安全な区切りで行います。

- **再開:** 再起動後はドライブやアカウントに再接続し（Windows では同じドライブ文字）、「ジョブ」→「再開」を選びます。元に戻せるのは再開後の転送分だけです。「元に戻す」「やり直す」は前の操作が終わってから繰り返してください。
- **Linux・macOS:** 通常ファイルを別のディスクの新しい名前に移動するときは、コピーを照合してから原本をゴミ箱に移します。ローカルのゴミ箱を使えるマウントでは SSH の有無にかかわらず新規コピーを元に戻せます。上書きには非公開の作業フォルダー、NFS での新規作成にはハードリンクが必要です。Linux ではディスク間の移動やコピーの取り消しに同じファイルシステム上の自分専用のゴミ箱が必要です。
- **Windows:** NTFS と共有ドライブの間で移動するときはファイルごとに確認します。原本の復元には「元に戻す」ではなく、ローカルなら「ジョブ」→「移動記録を表示」を使います。共有上では `.iris-recovery` の付いたファイルを元の名前に戻してください。

#### SFTP とマウントした共有

**SFTP への直接接続は読み取り専用です。** 切断やタイムアウトの後は接続先を選び直してください。接続開始から 30 秒でタイムアウトします。サーバーによってはファイルの種類を判定できません。

**マウントした SMB/NFS 共有:** 両方のパスが同じファイルを指し、変更が双方向に反映される場合に限り SSH 転送を有効にしてください。条件を満たすコピーや移動では双方向に SFTP を使います。共有からのコピーではサイズと更新日時だけを照合し、内容までは確認しません。送信前には一時ファイルを両方のパスから確認します。Linux・macOS では移動中に送信済みのデータを並行して照合できます。大きな共有への移動アップロードでは、送信中に固定した原本のハッシュを計算し、同じ非公開ステージからの全読み戻しと照合するため、原本をもう一度読みません。サーバーが許可する場合は、確認済み範囲を別の SFTP チャネルで並行して読み戻し、共有側にも確認済みデータの書き込みを促します。最後にサーバー同期と照合を完了します。Linux では共有からの移動時に受信中からディスクへの書き込みを始め、末尾の書き込みと照合を並行して進めます。移動では保存先への書き込み完了を待つため、コピーより時間がかかる場合があります。

- 移動では照合のため通信量が 2 倍になることがあります。アップロード後の保存に失敗した場合は原本を残します。
- 接続先を一意に決められない場合、必要なハードリンクを開けない場合、サーバーが必要な書き込み同期に対応しない場合はマウントを使います。要求のタイムアウト後は、そのジョブの同じ接続先への以降の転送にマウントを使います。
- サーバー、ポート、ユーザー、認証方法、鍵ファイルの変更後はパスワードまたは鍵のパスフレーズを再入力してください。

### テスト済み環境

リリース用パッケージの起動チェックは Ubuntu 24.04 LTS（x86_64）、macOS 26.7.3（Apple Silicon／arm64）、Windows Server 2025（x64）で成功しました。通常の CI テストは Ubuntu 26.04 LTS でも実行しました。macOS 14.0 はこのビルドの最低デプロイメント対象ですが、macOS 14 自体では直接実行確認していません。

**ライセンス情報:** `THIRD-PARTY-NOTICES.txt` にリンクした Rust ライブラリと同梱フォントのライセンスを記載しています。Windows では `Iris.exe` と同じフォルダー、macOS では Finder で `Iris.app` の「パッケージの内容を表示」を選んだ先の `Contents/Resources`、Linux では `usr/share/doc/iris` にあります。
