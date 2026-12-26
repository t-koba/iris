# Iris — first public release

Iris is a cross-platform file manager for local disks, network shares, and cloud storage. Browse local folders, NFS/SMB shares, SFTP, S3, pCloud, Google Drive, OneDrive, and HTTPS WebDAV in one workspace. Drag files from another application into a pane to copy or move them to the folder shown, keeping their names. Two panes, tabs, list/grid views, and virtual scrolling help with large folders; previews cover common photos, embedded RAW images, video, and PDFs. Search includes names, file details, GPS bounds, subfolders, and PDF text. On Windows, folder listings show sizes and dates from directory entries without opening each file; cloud-sync placeholders remain ordinary entries, not links. For copies from mounted shares to a local disk, enable the SFTP mapping only after checking that the mapped SSH folder contains the same files. Each file uses the normal conflict and Undo rules. Files in one copy job share the SSH connection; if login fails, Iris uses the mount for that mapping. Iris only reads through SFTP and omits raw SSH diagnostics from transfer logs.

## Downloads

- **macOS 14 or later, Apple Silicon (arm64) only:** `Iris-macos.zip` (app) or `Iris-macos.pkg` (installer).
- **Linux:** `iris_<version>_amd64.deb` for Debian/Ubuntu, or `Iris-linux-appdir.tar.gz` (an AppDir archive, not an AppImage); startup was tested on Ubuntu 24.04 LTS x86_64.
- **Windows x64:** `Iris-windows.zip` (portable) or `Iris-windows-setup.exe` (per-user installer). Both require Microsoft's Visual C++ Redistributable for Visual Studio 2015–2022 (x64).

`THIRD-PARTY-NOTICES.txt` lists the Rust libraries linked for your platform, their versions and declared licenses, the bundled fonts, and their licenses and acknowledgments, including notices for embedded math routines. Find it beside `Iris.exe` on Windows, inside `Iris.app` under `Contents/Resources` on macOS (Finder → Show Package Contents), or under `usr/share/doc/iris` in the Linux package.

Each artifact has a matching `.sha256` file; verify it before installing. A match confirms byte equality only, not publisher identity or safety. These releases are unsigned and not notarized; follow the installation guides to handle OS warnings safely.

## Tested environments

Release-package startup checks passed on Ubuntu 24.04 LTS (x86_64), macOS 26.7.3 (Apple Silicon/arm64), and Windows Server 2025 (x64); the general CI suite also ran on Ubuntu 26.04 LTS. macOS 14.0 is the minimum deployment target for this build, but macOS 14 itself was not directly tested.

## Before using it with important files

This is Iris's first public release. Native screen-reader support is not available yet. PDF text search does not perform OCR and may not extract every document's text; supported operations also vary by connection. When Iris performs a copy-delete move, it verifies the destination before deleting the source. S3 moves have additional restrictions, require a non-null version ID on standard AWS endpoints, and cannot be undone. Wait for each Undo or Redo to finish. Pressing the shortcut again while Iris is busy leaves the next entry untouched. You can undo successive moves of the same file within a local volume. Undo checks local copies again just before moving them to Trash. Undo and Redo recheck local move sources even after a restart. If Undo stops partway, Redo covers the copies already removed and Undo retries only the rest. A new window leaves transfers owned by other windows alone. After a restart, interrupted transfers appear paused in Jobs. Reconnect missing drives or accounts (use the original drive letter on Windows), then choose Resume. Completed and canceled transfers stay closed. Canceling an S3 upload releases transfer slots even if the server stops responding. Iris tries to remove known unfinished uploads and retries when the same account reconnects. Undo covers only files copied or moved after resuming. Local symbolic links are copied as links or refused, never uploaded as their targets. Folder merges and overwrites do not follow local destination links. Windows cloud folders are distinguished from junctions. Local copies and writes through the NFS adapter need extra space to save the old contents before overwriting. On Linux and macOS, new files can be copied to drives where others can read but not change temporary files. Overwrites require a private temporary folder. If recovery fails, check the backup location shown in the transfer error before retrying. Keep backups of irreplaceable data and try expected operations with noncritical copies first. Decoder panics are isolated to the affected preview; they do not close Iris.

## 日本語

Iris は、ローカルディスク、ネットワーク共有、クラウドストレージを一つの画面で扱うクロスプラットフォームのファイルマネージャーです。ローカルフォルダー、NFS/SMB、SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV を閲覧できます。ほかのアプリからペインにファイルをドラッグして、表示中のフォルダーに元の名前のままコピーや移動ができます。2 ペイン、タブ、リスト／グリッド表示、大きなフォルダー向けの仮想スクロールを備え、一般的な写真、RAW の埋め込みプレビュー、動画、PDF をプレビューできます。名前やファイル情報、GPS 範囲、サブフォルダー、PDF 本文で検索できます。Windows ではファイルを個別に開かずに一覧にサイズと日時を表示し、クラウド同期のプレースホルダーをリンクと誤認しません。 マウントした共有からローカルディスクへコピーする際は、SSH 側が同じファイルを指すことを確認してから SFTP マッピングのチェックをオンにしてください。ファイルごとに通常の競合処理と取り消しのルールが適用されます。同じコピージョブでは SSH 接続を共有し、ログインに失敗するとそのマッピングではマウント経由でコピーします。SFTP は読み取り専用です。転送ログには SSH の診断出力をそのまま記録しません。

### ダウンロード

- **macOS 14 以降、Apple Silicon（arm64）のみ:** `Iris-macos.zip`（アプリ）または `Iris-macos.pkg`（インストーラ）。
- **Linux:** Debian/Ubuntu 向けの `iris_<version>_amd64.deb`、または `Iris-linux-appdir.tar.gz`（AppImage ではなく AppDir アーカイブ）。
- **Windows x64:** `Iris-windows.zip`（ポータブル版）または `Iris-windows-setup.exe`（ユーザー単位のインストーラ）。どちらも Microsoft Visual C++ Redistributable for Visual Studio 2015–2022（x64）が必要です。

`THIRD-PARTY-NOTICES.txt` には各 OS 向けにリンクした Rust ライブラリのバージョンとライセンス宣言、同梱フォント、組み込みの数学関数を含むライセンスと謝辞を記載しています。Windows では `Iris.exe` と同じフォルダー、macOS では Finder で `Iris.app` の「パッケージの内容を表示」を選び、 `Contents/Resources`、Linux ではパッケージ内の `usr/share/doc/iris` にあります。

各成果物には対応する `.sha256` ファイルがあります。インストール前に照合してください。一致はバイト列が同じことを示すだけで、公開者の認証や安全性を保証しません。リリースは署名・公証されていないため、OS の警告には導入ガイドに従って安全に対処してください。

### テスト済み環境

リリース用パッケージの起動チェックは Ubuntu 24.04 LTS（x86_64）、macOS 26.7.3（Apple Silicon／arm64）、Windows Server 2025（x64）で成功しました。通常の CI テストは Ubuntu 26.04 LTS でも実行しました。macOS 14.0 はこのビルドの最低デプロイメント対象ですが、macOS 14 自体では直接実行確認していません。

### 大切なファイルを扱う前に

初めての公開リリースです。ネイティブのスクリーンリーダー対応はまだありません。PDF 本文検索は OCR を行わず、文書のテキストをすべて抽出できるとは限りません。接続先によって利用できる操作も異なります。コピー後に元を削除する Move では、削除前にコピー先を検証します。S3 の Move には追加の制限があり、標準 AWS エンドポイントで null ではないバージョン ID が必要で、元に戻せません。元に戻す操作ややり直しは、完了を待ってから次の操作を行ってください。処理中にもう一度キーを押しても次の履歴は消費されません。同じファイルを同一のローカルボリューム内で続けて移動した場合も順に元に戻せます。ローカルへのコピーはごみ箱に移す直前にも確認します。移動を元に戻す際ややり直す際は、再起動後もローカルの移動元が同じファイルかを再確認します。途中で止まった場合、削除済みのコピーだけをやり直すことができ、元に戻す操作は残りだけを再試行します。新しいウィンドウは他のウィンドウで管理中の転送を引き継ぎません。再起動後は中断した転送が一時停止状態でジョブに表示されます。必要なドライブやアカウントに再接続してから再開してください。Windows では元のドライブ文字を使ってください。完了済みやキャンセル済みの転送は再開の対象になりません。S3 が応答しなくてもキャンセル時に転送枠を解放します。記録済みの未完了アップロードの削除を試み、失敗した場合は同じ接続先への再接続時に再試行します。元に戻せるのは再開後にコピーまたは移動したファイルだけです。ローカルのシンボリックリンクはリンクとしてコピーできない場合、リンク先をアップロードせずエラーにします。フォルダーの統合や上書きでは転送先のローカルリンクをたどりません。Windows のクラウドフォルダーはジャンクションと区別します。ローカルコピーや NFS 経由で上書きする際は、元の内容を保存するための空き容量も必要です。Linux と macOS では、他の人が一時ファイルを読み取れても変更できなければ新規コピーが可能です。上書きには所有者専用の一時フォルダーが必要です。復元に失敗したら、再試行の前に転送エラーに表示されたバックアップ先を確認してください。重要なデータはバックアップし、使い捨て可能なコピーで操作を試してください。デコーダがパニックしても影響はそのプレビューに限られ、Iris は終了しません。
