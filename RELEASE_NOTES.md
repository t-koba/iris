# Iris — first public release

Iris is a cross-platform file manager for local disks, network shares, and cloud storage. Browse local folders, NFS/SMB shares, SFTP, S3, pCloud, Google Drive, OneDrive, and HTTPS WebDAV in one workspace. Two panes, tabs, list/grid views, and virtual scrolling help with large folders; previews cover common photos, embedded RAW images, video, and PDFs. Search includes names, file details, GPS bounds, subfolders, and PDF text.

## Downloads

- **macOS 14 or later, Apple Silicon (arm64):** `Iris-macos.zip` (app) or `Iris-macos.pkg` (installer).
- **Linux:** `iris_<version>_amd64.deb` for Debian/Ubuntu, or `Iris-linux-appdir.tar.gz` (an AppDir archive, not an AppImage).
- **Windows x64:** `Iris-windows.zip` (portable) or `Iris-windows-setup.exe` (per-user installer). Both require Microsoft's Visual C++ Redistributable for Visual Studio 2015–2022 (x64).

Each release package includes a readable third-party notice file for the Rust runtime dependencies linked into that platform's build and bundled fonts, with their license and copyright texts. Each artifact also has a matching `.sha256` file for checking download integrity.

## Before using it with important files

This is Iris's first public release. Native screen-reader support is not available yet. PDF text search does not perform OCR and may not extract every document's text; supported operations also vary by connection. When Iris performs a copy-delete move, it verifies the destination before deleting the source. S3 moves have additional restrictions, require a non-null version ID on standard AWS endpoints, and cannot be undone. Keep backups of irreplaceable data and try expected operations with noncritical copies first. Decoder panics are isolated to the affected preview; they do not close Iris.

## 日本語

Iris は、ローカルディスク、ネットワーク共有、クラウドストレージを一つの画面で扱うクロスプラットフォームのファイルマネージャーです。ローカルフォルダー、NFS/SMB、SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV を閲覧できます。2 ペイン、タブ、リスト／グリッド表示、大きなフォルダー向けの仮想スクロールを備え、一般的な写真、RAW の埋め込みプレビュー、動画、PDF をプレビューできます。名前やファイル情報、GPS 範囲、サブフォルダー、PDF 本文で検索できます。

### ダウンロード

- **macOS 14 以降、Apple Silicon（arm64）:** `Iris-macos.zip`（アプリ）または `Iris-macos.pkg`（インストーラ）。
- **Linux:** Debian/Ubuntu 向けの `iris_<version>_amd64.deb`、または `Iris-linux-appdir.tar.gz`（AppImage ではなく AppDir アーカイブ）。
- **Windows x64:** `Iris-windows.zip`（ポータブル版）または `Iris-windows-setup.exe`（ユーザー単位のインストーラ）。どちらも Microsoft Visual C++ Redistributable for Visual Studio 2015–2022（x64）が必要です。

各リリースパッケージには、そのプラットフォームのビルドでリンクされる Rust ランタイム依存関係と同梱フォントについて、ライセンス本文と著作権表示を含む読みやすい第三者通知ファイルが含まれます。各成果物には、ダウンロードの整合性を確認するための対応する `.sha256` ファイルもあります。

### 大切なファイルを扱う前に

初めての公開リリースです。ネイティブのスクリーンリーダー対応はまだありません。PDF 本文検索は OCR を行わず、文書のテキストをすべて抽出できるとは限りません。接続先によって利用できる操作も異なります。コピー後に元を削除する Move では、削除前にコピー先を検証します。S3 の Move には追加の制限があり、標準 AWS エンドポイントで null ではないバージョン ID が必要で、元に戻せません。重要なデータはバックアップし、使い捨て可能なコピーで操作を試してください。デコーダがパニックしても影響はそのプレビューに限られ、Iris は終了しません。
