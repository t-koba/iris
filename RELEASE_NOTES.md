# Iris — first public release

Iris is a cross-platform file manager for local disks, network shares (SMB/NFS), read-only SFTP, S3, pCloud, Google Drive, OneDrive and HTTPS WebDAV. Use two panes and tabs to compare folders, or drag files onto a folder to copy or move them.

View photos, embedded RAW previews, videos and PDFs even when the thumbnail cache is unavailable. Automatic previews skip named pipes and files flagged as online-only. On Linux, Iris checks the mount before opening a source, even for shared thumbnails. Search subfolders by name, file details, GPS area or PDF text. Results appear as folders are scanned, without saving a search index. Refresh reruns the search; clearing it restores the folder listing. Keyboard focus stays on your chosen file. A click before a refresh and one after it won’t open a different file. PDF searches scan each document once and find short substrings inside words. They do not perform OCR and may miss text. **Native screen-reader support is not available yet.**

## Downloads

- **macOS 14 or later, Apple Silicon (arm64) only:** `Iris-macos.zip` (app) or `Iris-macos.pkg` (installer).
- **Linux x86_64:** `iris_<version>_amd64.deb` for Debian/Ubuntu, or `Iris-linux-appdir.tar.gz` (an AppDir archive, not an AppImage); tested on Ubuntu 24.04 LTS x86_64.
- **Windows x64:** `Iris-windows.zip` (portable) or `Iris-windows-setup.exe` (per-user installer). Both require Microsoft's Visual C++ Redistributable for Visual Studio 2015–2022 (x64).

Verify the matching `.sha256` file before installation. Read the OS warnings at the end of this page before opening the download.

## Before using it with important files

This is Iris's first public release. **Keep backups of irreplaceable data** and try operations on disposable copies first. Available operations vary by connection.

- **Moves:** For copy-then-delete moves, Iris checks the destination before deleting the source. S3 moves cannot be undone and require a non-null version ID on standard AWS endpoints.
- **Overwrites:** Allow extra space for the previous contents on local disks and NFS. On Linux and macOS, overwrites need a private staging folder. If recovery fails, check the backup location in the error before retrying.
- **Links:** Iris copies local symbolic links as links or refuses them rather than uploading their targets. Folder merges and overwrites do not follow local destination links.
- **Interrupted transfers:** After restarting, reconnect the drive or account (same drive letter on Windows), then choose **Resume** in **Jobs**. Undo covers only files transferred after resuming. Wait for each Undo or Redo to finish.
- **Mounted shares:** Enable an optional SFTP download mapping only if the SSH folder points to the same files. If login fails, Iris copies through the mount.

## Tested environments

Release-package startup checks passed on Ubuntu 24.04 LTS (x86_64), macOS 26.7.3 (Apple Silicon/arm64), and Windows Server 2025 (x64); the general CI suite also ran on Ubuntu 26.04 LTS. macOS 14.0 is the minimum deployment target for this build, but macOS 14 itself was not directly tested.

**Third-party notices:** `THIRD-PARTY-NOTICES.txt` lists linked Rust libraries, bundled fonts and their licenses. Look beside `Iris.exe` on Windows, inside `Iris.app` under `Contents/Resources` on macOS (Finder → Show Package Contents), or under `usr/share/doc/iris` on Linux.

## 日本語

Iris はローカルディスク、ネットワーク共有（SMB/NFS）、読み取り専用の SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV を扱えるファイルマネージャーです。2 ペインとタブでフォルダーを見比べたり、ファイルをフォルダーにドラッグしてコピーや移動をしたりできます。

サムネイルキャッシュが使えなくても、写真、RAW に埋め込まれたプレビュー画像、動画、PDF を表示できます。名前付きパイプやオンライン専用と判定したファイルは自動プレビューの対象外です。Linux では共有サムネイルの利用時も、元ファイルを開く前にマウントの種類を確認します。名前、ファイル情報、GPS の範囲、PDF 本文でサブフォルダーも検索できます。検索用の索引は保存せず、フォルダーを調べながら結果を表示します。更新すると再検索し、検索を解除すると元のフォルダーの一覧に戻ります。結果が増えても選んだファイルにフォーカスが残り、一覧の更新前後のクリックはダブルクリックになりません。PDF 本文は検索ごとに一度だけ読み取り、単語の一部や一文字でも検索できます。OCR を行わず、一部の文字を抽出できない場合があります。**ネイティブのスクリーンリーダー対応はまだありません。**

### ダウンロード

- **macOS 14 以降、Apple Silicon（arm64）のみ:** `Iris-macos.zip`（アプリ）または `Iris-macos.pkg`（インストーラ）。
- **Linux x86_64:** Debian/Ubuntu 向けの `iris_<version>_amd64.deb`、または `Iris-linux-appdir.tar.gz`（AppImage ではなく AppDir アーカイブ）。
- **Windows x64:** `Iris-windows.zip`（ポータブル版）または `Iris-windows-setup.exe`（ユーザー単位のインストーラ）。どちらも Microsoft Visual C++ Redistributable for Visual Studio 2015–2022（x64）が必要です。

インストール前に対応する `.sha256` ファイルと照合してください。署名・公証については末尾の注意事項と導入ガイドをご覧ください。

### 大切なファイルを扱う前に

初めての公開リリースです。**重要なデータはバックアップ**し、まず不要なコピーで操作を試してください。接続先によって利用できる操作が異なります。

- **移動:** コピー後に元を削除する場合、削除前にコピー先を検証します。S3 の移動は元に戻せません。標準 AWS エンドポイントでは null ではないバージョン ID が必要です。
- **上書き:** ローカルディスクと NFS では元の内容を保存する空き容量が必要です。Linux と macOS では所有者専用の一時フォルダーも必要です。復元に失敗したら、再試行前にエラーに表示されたバックアップ先を確認してください。
- **リンク:** ローカルのシンボリックリンクはリンクとしてコピーできない場合、リンク先をアップロードせずエラーにします。フォルダーの統合や上書きでは転送先のローカルリンクをたどりません。
- **中断した転送:** 再起動後、ドライブやアカウントに再接続し（Windows では元のドライブ文字を使用）、ジョブから再開してください。元に戻せるのは再開後に転送したファイルだけです。取り消しややり直しは完了を待ってから次の操作を行ってください。
- **マウントした共有:** SSH 側が同じファイルを指すことを確認してから、ダウンロード用の SFTP マッピングを有効にしてください。ログインに失敗するとマウント経由でコピーします。

### テスト済み環境

リリース用パッケージの起動チェックは Ubuntu 24.04 LTS（x86_64）、macOS 26.7.3（Apple Silicon／arm64）、Windows Server 2025（x64）で成功しました。通常の CI テストは Ubuntu 26.04 LTS でも実行しました。macOS 14.0 はこのビルドの最低デプロイメント対象ですが、macOS 14 自体では直接実行確認していません。

**ライセンス情報:** `THIRD-PARTY-NOTICES.txt` にリンクした Rust ライブラリと同梱フォントのライセンスを記載しています。Windows では `Iris.exe` と同じフォルダー、macOS では Finder で `Iris.app` の「パッケージの内容を表示」を選んだ先の `Contents/Resources`、Linux では `usr/share/doc/iris` にあります。
