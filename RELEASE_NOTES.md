# Iris — first public release

Iris is a cross-platform file manager for local disks, mounted SMB/NFS shares, read-only SFTP, S3, pCloud, Google Drive, OneDrive, and HTTPS WebDAV. Packages are available for macOS 14+ on Apple Silicon, Linux x86_64, and Windows x64.

## Browse, find, and preview

- View two folders side by side, switch between list and grid layouts, and use tabs to keep locations open.
- Grid navigation and incremental listings stay responsive as folders grow.
- OneDrive folder listings request larger Graph pages to reduce sequential network requests on large folders; continuation links still control pagination.
- Large SFTP folders show their first entries sooner even when a server omits entry types; later pages use a small ordered request window on high-latency connections.
- S3 folders show their first 100 rows sooner on slow connections, then continue in larger pages.
- Rapid grid scrolling prioritizes visible previews by cancelling thumbnail work for items scrolled past on remote locations.
- Search folders by name, file details, GPS area, or PDF text. PDF search does not perform OCR.
- On Windows, UNC and mapped network-drive listings use larger directory batches to reduce remote round trips; local disks keep the existing listing path.
- Invalid date-range endpoints now warn instead of silently widening a filter.
- Linux shares mounted through GVFS can use batched file details for native filename bytes, including names that are not UTF-8, reducing per-file metadata requests for size/date sorting and filtering. If enumeration stalls, Iris falls back before showing entries or reports an incomplete listing after showing some, rather than waiting indefinitely.
- Preview photos and embedded RAW images, video, PDFs, and text. Online-only files are not downloaded for automatic previews. HEIC previews use an embedded thumbnail when one meets the requested size, falling back to the full image otherwise. The managed memory budget covers retained thumbnails, whole-file media input buffers, transfer buffers, and decoded pixels for standard full-image previews; specialized decoder working memory, direct backend thumbnails, and total process memory are outside this limit. When capacity is unavailable, whole-file inputs and standard pixel decodes wait while least-recently-used thumbnails are reclaimed; waiting previews are canceled with the job. Remote image input is staged in a temporary file before waiting for decoded-pixel capacity.
- Periodic preview-cache cleanup handles large catalogs more efficiently: it checks folder snapshots by expiry and removes oldest thumbnails without sorting the entire cache when the size limit is reached.
- Saved thumbnails are read and removed only inside Iris’s owned thumbnail cache, so stale catalog paths cannot affect unrelated files.

## Copy, move, and recover

- File jobs show progress and keep conflict choices and cancellation per file. Canceling during the initial source-folder listing stops before the destination folder is created. Canceling a symlink copy or move before its link operation starts leaves the source and existing destination untouched; completed files stay in place. Check both locations before retrying an interrupted move.
- WebDAV copy, move, and overwrite uploads reject known file/folder type mismatches. New destinations use create-only requests; a remote type change after inspection can still race the mutation.
- Moves verify the destination before removing the source when the connection supports safe recovery. Undo and recovery options vary by operating system and destination; Windows moves between local NTFS and mounted SMB shares use **Jobs → View Move records** for local sources; a share source leaves a `.iris-recovery` file for manual recovery.
- Windows keeps provider-identified system-mapped SMB/NFS shares on the correct route after refresh and at startup. Canonicalized SMB paths that Windows returns as verbatim UNC roots remain attached to their mapped share or subfolder, including server/share case differences, and use the same file identity as the mapped-drive spelling for safe move handling; other remote drives stay local.
- With an SSH mapping for a mounted SMB/NFS share, eligible regular-file copies and moves to or from a separate local disk can carry data over SFTP per file. Conflicts and destination installation remain in the normal transfer path. Use a mapping only when both paths refer to the same files and changes are visible both ways. If a mapping is ambiguous or the server cannot provide required synchronization, Iris uses the mount instead. Verified network moves may use extra bandwidth and take longer than copies. Mapped SFTP moves avoid redundant SFTP or local-stage writes for all-zero blocks while continuing to verify the complete file.

## Connections and availability

- Direct SFTP connections are read-only. S3 moves require a non-null object version ID on standard AWS endpoints and cannot be undone.
- If Iris cannot initialize the OS credential store temporarily, later credential operations retry setup after the store becomes available, without requiring an Iris restart.
- On Linux, System appearance follows the desktop light or dark theme; choose Light or Dark to override it. Native screen-reader support is not available yet.
- Release packages include SHA-256 checksums and third-party notices generated offline from verified package files or exact locally pinned license texts. See the README and connection guides for provider-specific operations and recovery steps.

This is Iris's first public release. Back up irreplaceable files and try operations on disposable copies before relying on them.

## 日本語

Iris は、ローカルディスク、マウントした SMB/NFS 共有、読み取り専用 SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV を扱えるクロスプラットフォームのファイルマネージャーです。macOS 14 以降の Apple Silicon、Linux x86_64、Windows x64 向けのパッケージを提供します。

### 閲覧・検索・プレビュー

- 2 つのフォルダーを並べて表示し、リスト／グリッド表示やタブを使って場所を切り替えられます。
- フォルダーが大きくなっても、グリッド操作と一覧の段階的な更新の応答性を保ちます。
- OneDrive のフォルダー一覧では Microsoft Graph に大きなページを要求し、大きなフォルダーでの逐次ネットワーク要求を減らします。続きの取得はサービスが返すリンクに従います。
- SFTP サーバーが一覧項目の種類を省略する場合でも、大きなフォルダーの先頭項目を先に表示し、遅延の大きい接続では続きの一覧を順序を保った少数の要求で並行取得します。
- S3 の一覧では、低速な接続でも最初の 100 件を早く表示し、その後は大きなページ単位で続けて確認します。
- リモートの場所でグリッドをすばやくスクロールすると、画面外になった項目のサムネイル処理を取り消し、表示中のプレビューを優先します。
- 名前、ファイル情報、GPS の範囲、PDF 本文でフォルダーを検索できます。PDF の OCR は行いません。
- Windows では UNC パスとマップ済みネットワークドライブの一覧取得で大きなバッチを使い、ネットワーク往復を減らします。ローカルディスクの一覧取得は従来どおりです。
- 日付範囲の端点が不正な場合は警告し、検索範囲が意図せず広がることを防ぎます。
- Linux では、GVFS 経由でマウントした共有が対応する場合、UTF-8 以外のファイル名も含めて一覧情報を一括取得し、サイズ／日付の並べ替えや絞り込みでの個別メタデータ要求を減らします。一覧取得が停止した場合、項目を表示する前は通常のファイルシステム経由に切り替え、表示開始後は未完了として報告するため、無期限に待ち続けません。
- 写真、RAW の埋め込み画像、動画、PDF、テキストをプレビューできます。オンライン専用ファイルは自動プレビューのためにダウンロードしません。HEIC は要求サイズを満たす埋め込みサムネイルがあれば先に使い、なければ画像全体をデコードします。管理対象メモリの予算は保持サムネイル、メディアファイル全体の入力バッファ、転送バッファ、標準画像経路で全体をデコードするプレビューのピクセルバッファに適用します。専用デコーダーの作業メモリ、バックエンドの直接サムネイル、プロセス全体の使用量はこの上限の対象外です。全体読み込みが必要な入力や標準画像のピクセルデコードが予算を使えない場合は、容量が空くまで待ち、必要に応じて古いサムネイルを解放します。待機中のプレビューはキャンセルできます。リモート画像入力はピクセル容量を待つ間、一時ファイルに退避します。
- 大きなカタログのプレビューキャッシュ整理では、フォルダー一覧を有効期限で確認し、容量超過時も全サムネイルを並べ替えず古いものから削除します。
- 保存済みサムネイルの読み込みと削除は Iris が所有するキャッシュ内に限定し、古いカタログのパスから無関係なファイルを読み取ったり削除したりしません。

### コピー・移動・復旧

- ファイルごとに進行状況と競合の選択を管理します。フォルダー転送前の元一覧取得中にキャンセルすると、転送先フォルダーを作成する前に停止します。シンボリックリンクのコピー／移動は、リンク操作の開始前にキャンセルすると元のリンクと既存の転送先を変更しません。完了済みのファイルは残ります。移動が中断した場合は、再試行前に移動元と移動先を確認してください。
- WebDAV のコピー／移動／上書きアップロードでは、確認できたファイル／フォルダー種別の不一致を拒否します。新規の転送先は作成のみの要求で扱いますが、確認後に接続先で種類が変わると競合する可能性があります。
- 安全な復旧が可能な接続では、移動先を照合してから原本を削除します。「元に戻す」と復旧方法は OS や接続先によって異なります。Windows ではローカル NTFS とマウント済み SMB 共有の間で移動できます。ローカルの原本は「ジョブ」→「移動記録を表示」から、共有上の原本は `.iris-recovery` ファイルから手動で復元します。
- Windows ではネットワークプロバイダーに基づいてシステムにマウントした SMB/NFS 共有を識別し、ボリューム更新後や起動時も正しい共有経路を維持します。Windows が拡張 UNC ルートとして返す SMB の正規化パスも、マップ先が共有内のサブフォルダーの場合やサーバー名／共有名の大文字・小文字が異なる場合を含め、元のマップ済み共有に対応します。マップ済みドライブ表記と同じ項目として認識し、共有に適した安全な移動処理を行います。その他のリモートドライブはこれらの共有として扱いません。
- マウントした SMB/NFS 共有に SSH マッピングを設定すると、別のローカルディスクとの間で条件を満たす通常ファイルのコピーや移動データを SFTP でファイル単位に転送できます。競合処理と転送先への公開は通常の転送経路に残ります。両方のパスが同じファイルを指し、変更が双方向に反映される場合だけ有効にしてください。マッピングが曖昧な場合やサーバーが必要な同期に対応しない場合は、マウント経由で転送します。ネットワーク上の移動は照合のためコピーより通信量が増え、時間がかかる場合があります。マウントした SFTP 移動では、全ゼロのブロックについて不要な SFTP またはローカルステージへの書き込みを省きながら、ファイル全体の照合を続けます。

### 接続先と提供環境

- SFTP への直接接続は読み取り専用です。標準の AWS エンドポイントで S3 を移動するには null 以外のオブジェクトバージョン ID が必要で、取り消せません。
- OS 資格情報ストアを一時的に初期化できない場合、後続の資格情報操作で再試行します。ストアが利用可能になった後も Iris の再起動は不要です。
- Linux の「システム」外観はデスクトップのライト／ダーク設定に追従します。「ライト」または「ダーク」で上書きできます。ネイティブのスクリーンリーダーにはまだ対応していません。
- パッケージには SHA-256 チェックサムと、検証済みのパッケージ内ファイルまたは正確にローカル固定したライセンス文書からオフライン生成するサードパーティ通知を同梱しています。接続先ごとの操作や復旧方法は README と各接続ガイドをご覧ください。

Iris の最初の公開リリースです。重要なファイルはバックアップし、信頼する前に不要なコピーで操作を試してください。
