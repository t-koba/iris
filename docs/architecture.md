# アーキテクチャ

Iris は Cargo ワークスペースで、18 のクレートに分かれています。画面は [iced](https://iced.rs) の Elm 型アーキテクチャ（状態 → メッセージ → 更新 → 描画）で作り、ファイル操作やサムネイル生成などの重い処理は Tokio のタスクで UI スレッドの外で動かします。

## クレートの構成

```mermaid
graph TD
    ui[ui-shell] --> transfer
    ui --> backends
    ui --> thumb[thumb-preview]
    ui --> search
    ui --> catalog
    ui --> jobstore
    ui --> remote[remote-transport]
    ui --> sub[subscription-manager]
    ui --> path[path-service]
    ui --> auth
    ui --> platform[platform-integration]
    transfer --> backends
    transfer --> jobstore
    backends --> smb[smb-client]
    backends --> auth
    backends --> platform
    auth --> platform
    remote --> platform
    sub --> platform
    transfer --> core[core-domain]
    backends --> core
    thumb --> core
    search --> core
    catalog --> core
    jobstore --> core
    remote --> core
```

| クレート | 役割 |
|---|---|
| `core-domain` | 全体で共有する型と取り決め。ストレージの共通インターフェース `BackendAdapter`、オブジェクト・一覧・メタデータの型、ファイル種別の判定（`media`）、ジョブのイベント、メモリ予算、SQLite の共通設定（`sqlite` フィーチャー） |
| `backends` | `BackendAdapter` の実装。ローカル（NFS マウントを含む）、SMB、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV |
| `smb-client` | SMB2/3 の独自クライアント。OS のマウントを使わず、NTLMv2 認証・署名・暗号化・サーバー側コピーまで自前で扱う |
| `transfer` | コピー・移動の実行。方式の選択、チャンク転送、検証、再試行、ジョブ管理 |
| `jobstore` | 転送ジョブを SQLite に保存し、アプリ再起動後に再開できるようにする |
| `catalog` | 一覧とサムネイルのキャッシュ索引（SQLite）と、セッション限りの暗号化キャッシュ |
| `thumb-preview` | サムネイルとプレビューの生成、EXIF などのメタデータ抽出 |
| `search` | フィルタと再帰検索。ファイルの逐次走査、本文の照合、あいまい一致 |
| `remote-transport` | 読み取り専用の `SftpAdapter`、マウント済みの SMB/NFS 共有と SSH ホストの対応表、SFTP によるコピー元の読み取りと一時ファイルへの書き込み |
| `subscription-manager` | フォルダの変更・ボリュームの抜き差し・クラウド接続の変化を監視して UI に知らせる |
| `path-service` | パスの正規化、表示用パス、URL の解析 |
| `auth` | pCloud のアクセストークン、Google Drive / OneDrive のリフレッシュ トークン、WebDAV の資格情報を OS の資格情報ストアに保存する |
| `platform-integration` | OS ごとの機能。マウント一覧、ごみ箱、資格情報ストア、ファイル監視、更新日時の設定、既定アプリ |
| `ui-shell` | アプリ本体（実行ファイル `Iris`）。画面、状態、設定、i18n と、各クレートをつなぐ `AppRuntime` |

`SftpAdapter` は `SftpClient` と SSH 認証を共有します。サーバーで解決したルートを起点に、ページ付き一覧、基本メタデータ、全体・範囲のストリーミング読み取りを提供します。型情報がない項目は LSTAT と有界な OPENDIR/CLOSE で確認します。OPENDIR の成功が示すのはディレクトリとして開けることだけで、シンボリックリンクの可能性は残るため型は不確定のままです。型確認が未対応・権限不足・要求上限でできなくても利用不能とは決めつけず、得られたサイズ・更新日時を保持し、不確定を明示して自動サムネイルを抑止します。明示的なプレビューは読み取り専用の範囲読み取りで試行できます。接続時はルートを OPENDIR/CLOSE で確認します。`russh-sftp` の UTF-8 デコードは不正なバイト列を U+FFFD に置き換えるため、リテラル文字との区別がつかない U+FFFD を含む名前は操作不可とし、ルートに含まれる場合は拒否します。ルートの検査はパスの字句上の範囲に限り、サーバー上のシンボリックリンクは隔離しません。サイドバーから開く SFTP 接続先はこの読み取り専用アダプターを使います。マウント済み共有の高速転送とは別の機能です。

`objc2-foundation` 0.2.2 が使うメインスレッドへの同期呼び出しは、`crates/dispatch-compat` から
公開版 `dispatch2` 0.3.1 に委譲します。旧 `dispatch` のソースは含みません。
コールバックのパニックは C 境界を越えず、呼び出し側で再開します。

描画に使う metal-rs 0.32 と wgpu-hal 27 が依存する `block` 0.1.6 は、`crates/block-compat` の Iris 所有の ABI glue で提供します。サードパーティーのフォークは固定せず、リリース済みの block2 0.6.2 から実行時 FFI シンボル `_NSConcreteStackBlock`、`_Block_copy`、`_Block_release` だけを使います。Iris 内にコピーしたソースは置きません（metal がこのクレートを使わなくなれば不要になります）。

`crates/lru-compat` は lru 0.16 の `pop_lru` に解放後使用（RUSTSEC-2026-0253）があるための Iris 所有のファサードです。iced_wgpu 経由で使われる `cryoglyph` 0.1.0 は lru 0.16 を要求しますが、修正済みの lru 0.18.5 を `lru_fixed` として再エクスポートし、ファサード自身は 0.16.4 として解決されます。これにより上流の `cryoglyph` を crates.io のチェックサム付きソースのまま使い、テキスト描画の実装をコピーせずに修正を適用します。ルートと detached fuzz の両方の `[patch.crates-io]` が同じファサードを指し、テキストアトラスの描画経路と同梱フォントは変えません。`cryoglyph` が lru 0.18.2 以上を直接要求するようになったら、このファサードとパッチを削除できます。

`crates/paste-compat` は RUSTSEC-2024-0436（paste はメンテナンス停止）に対する Iris 所有の小さな独立ファサードです。保守停止した `paste` の修正版を vendor に置かず、保守中の pastey 0.1.1 の proc macro（`paste`・`item`・`expr`）を再エクスポートして、rav1e などが要求する `paste = "1.0"` の API を提供します。

## ui-shell の中身

| モジュール | 内容 |
|---|---|
| `state` | 画面の状態（ペイン、タブ、選択、ダイアログ、設定値）。描画と更新のどちらからも参照する唯一の状態 |
| `messages` | 画面から届くメッセージの定義 |
| `update` | メッセージごとの状態更新。時間のかかる処理は `Task` として返し、結果は再びメッセージで受け取る |
| `views` / `widgets` / `app` | 描画。`widgets` には仮想スクロールのリストなどの独自ウィジェットがある |
| `runtime` | `AppRuntime`。ストレージの登録と解決、ディレクトリ一覧、転送の実行、サムネイル生成、ジョブの保存などをまとめる。クラウド接続先の非秘密メタデータは `cloud-accounts.json` に保存する。プロセスで 1 つだけ存在する |
| `config` | 設定ファイルの読み書き（`settings.json`・`layout.json`・`connections.json`） |
| `input` | キーボード、ドラッグ&ドロップ |
| `i18n` | Fluent による日本語・英語の文言（`i18n/{ja,en}/iris.ftl`） |

ユーザーごとのローカルデータディレクトリも設定ディレクトリも取得できない場合、ジョブとカタログはメモリ上だけに保持し、再起動後は復元できません。キャッシュには専用の一時ディレクトリを使い、GUI 終了時に削除します。これも作成できない場合はディスクキャッシュとリモートファイルの外部アプリでのオープンを無効にし、ローカルの閲覧は継続できます。暗号化セッションキャッシュを作成できない場合、対象のサムネイルは平文で保存せず、その都度生成します。クラウド接続先は復元せず、資格情報を変更する前に保存・削除を拒否します。

マウント済み共有の SSH 転送設定はレイアウトとは独立して保存し、確定後に実行中の設定に反映します。認証情報は `iris-ssh` サービスに新しい参照で保存します。書き込み前に新しい参照を削除待ちに登録し、`connections.json` の置換時に新しい参照を有効にして、使われなくなった参照を削除待ちに切り替えます。

保存済み SFTP 接続先は、マウント済み共有の転送対応表とは別に `connections.json` に保存します。パスワードと鍵のパスフレーズは OS の資格情報ストアの `iris-sftp` サービスに保存し、必要なときだけ読み込みます。資格情報を読み込めなくても接続先は残ります。使われなくなった資格情報の参照は削除待ちとして同じファイルに記録し、設定の読み込み・保存時に削除を再試行します。「設定 → 接続」で保存するとサイドバーの「SFTP」に表示されます。開くときに SSH ホスト鍵を検証して接続し、サーバーで解決したルートを表示します。接続済みならセッションを再利用します。開く操作はキャンセルでき、接続先の変更・削除後は、その接続先を表示していたタブがホームに戻ります。接続中のタブのパスはレイアウトに保存しません。

### アクセシビリティ

Iced 0.14 は AccessKit の意味ツリーを統合していません。Kudelma の [2026-11 spike](https://github.com/brylie/Kudelma/blob/main/docs/research/2026-11-a11y-beside-iced-spike.md) は `window::run` と macOS の `SubclassingAdapter` で Iced を fork せず既存ウィンドウに接続し、支援技術の操作をアプリの通常メッセージへ戻せることを示しています。ただし、その UI は Iris と異なり単一の plain-data snapshot から描画し、spike 自身も VoiceOver の名前・値の問題、フォーカス、モーダル、未対応ウィジェットを残し、Windows と Linux は未検証です。これは接続方法の実現可能性であり、Iris の完成した支援技術対応ではありません。

Iris には別の UI snapshot がなく、`AppState` から複数の view 関数が通常ウィジェットと仮想化リストを組み立てます。将来の意味ツリーはこの同じ状態・描画経路から名前、役割、選択、フォーカス、操作を導き、モーダルが入力を受け持つ間は背後の項目を無効化または隠す必要があります。別に手入れするツリーや定期的な全再構築は、画面と食い違い、更新コストも増やすため採用しません。

[AccessKit](https://accesskit.dev/) には Windows UI Automation、macOS NSAccessibility、Linux AT-SPI の adapter があります。Linux adapter `accesskit_unix` 0.24.2 の `zbus` 要件 `^5.19` は、[RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724.html) を修正した `zbus` 5.19.1 を受け入れます。Iced の Linux system-theme integration が使う `mundy` 0.2.3 の要件 `^5.0.0` も同じ修正版を受け入れます。Iris は Linux system-theme detection を有効にし、`Cargo.lock` で修正済み版を選びます。この修正でテーマ検出の依存は解決しますが、Iced 0.14 に意味ツリーや操作 lifecycle が加わるわけではありません。Linux の依存に例外を設けたり、自前 D-Bus adapter を追加したりする必要はありません。

**判断:** Linux system-theme integration は修正済み `zbus` で利用できますが、Iced 0.14 には native accessibility tree と action lifecycle がありません。支援技術向けに独立した UI tree を追加すると通常画面と食い違うため、採用しません。保守中の Iced release に三つの配布 OS を覆う統合が入った時点で、既存 view から共有 projection を導き、仮想リスト・選択・フォーカス・ダイアログ、各操作 widget の役割と action routing を検査してから各 OS の支援技術で確認します。Iced の upstream 状況は [issue #552](https://github.com/iced-rs/iced/issues/552) を参照します。

## 主な処理の流れ

### フォルダの表示

1. パスを決めると、まずキャッシュ索引に残っている一覧をすぐに表示します。
2. ローカルフォルダは初回表示と更新で共通の列挙処理を使います。初回は先頭の項目から順次表示し、隠し項目も含めて最後まで読めた一覧だけをキャッシュ索引に保存します。別のフォルダに移ると、前の読み込みを中止します。
3. macOS と Windows では、列挙時に得られるサイズや日時（L1）を名前と一緒に取り込みます。リンクなど名前と種類だけの項目（L0）は表示範囲を優先して後から取得し、並べ替えや絞り込みに必要なら範囲外も取得します。
4. フォルダの変更は `subscription-manager` が監視し、変化があれば一覧を読み直します。

リモートのストレージ（SMB・S3・pCloud・WebDAV・Google Drive・OneDrive）は `BackendAdapter::list_names` でページ単位に読みます。画面上は `/__iris_remote__/<backend_id>/...` という仮想パスで表します。

Google Drive 上の Google ドキュメント、スプレッドシート、スライド、図形描画は、それぞれ `.docx`、`.xlsx`、`.pptx`、`.svg` として表示され、コピー時にもその拡張子が付きます。Drive 上の名前やファイル ID は変わりません。エクスポートにはダウンロード権限が必要で、上限は 10,000,000 バイトです。エクスポートの部分読み取りや、その他の Google Workspace 形式の読み取りには対応しません。

Drive は同じ接続内でファイルやフォルダを ID のまま移動できます。Drive API v3 の `revisions.get` はファイル ID とリビジョン ID で特定のリビジョンを取得できますが、`files.update`（ゴミ箱への移動）と `files.delete` はファイル ID を対象とし、API リファレンスはリビジョンに条件付けた削除を保証していません。また、v2→v3 の比較表では Files の `etag` は v3 にありません ([revisions.get](https://developers.google.com/workspace/drive/api/reference/rest/v3/revisions/get)、[files.update](https://developers.google.com/workspace/drive/api/reference/rest/v3/files/update)、[files.delete](https://developers.google.com/workspace/drive/api/reference/rest/v3/files/delete)、[v2/v3 比較](https://developers.google.com/workspace/drive/api/guides/v2-to-v3-reference))。したがって、コピー後の確認とゴミ箱への移動の間に別の変更が入っても、その更新を残すことを証明できません。Drive を転送元とする別のバックエンドへの新規 Move はコピー前に拒否します。既存の宛先をスキップする場合、通常の Copy や明示的な削除、記録済みの Move の回復はこの制限の対象外です。

ダウンロード可能な既存 Drive バイナリファイルへのコピー上書きと、強い ETag と条件付き削除を提供する転送元から既存 Drive バイナリファイルへの移動（Move＋上書き）は、転送元バイト列と宛先の更新前内容をアプリ実行中だけ暗号化スナップショットに保持し、Undo/Redo に使います。Move は宛先のファイル ID を保ったまま転送元の内容を書き込み、宛先を検証してから転送元を条件付きで削除します。転送元に強い ETag と条件付き削除の両方がない場合は、宛先を書き換える前に拒否します。

Undo は保存した宛先内容を復元し、元の転送元パスにデータを再作成します。削除済み転送元の ID は一般に維持できないため、再作成後の ID を記録して Redo で検証します。転送元パスに想定外の項目がある場合や、宛先・転送元の現在内容がスナップショットと異なる場合は書き込みを拒否します。不確定な更新や削除の回復中はスナップショットを保持し、コピー上書きが保留中の Move 回復を破棄することはありません。Drive の比較と更新はサーバー上で原子的ではないため、比較直後の別の変更を完全には防げません。

### ローカルのネイティブ名と操作の安全性

一覧の `display_path` と名前は表示用の Unicode 文字列です。Unix の非 UTF-8 名や
Windows の不正な UTF-16 名は置換文字で表示しますが、実際にその置換文字を含む兄弟とは
別の識別子を持ちます。操作・ジョブ層はまだ文字列アドレスのため、元のパスが Unicode に
往復変換できない項目は `ObjectRef::local_path_is_lossy` を付け、読み取り・変更・転送を
明示的な Unsupported エラーで拒否します。通常の Unicode 名（日本語や実際の U+FFFD
を含む名前）は引き続き操作できます。

macOS の等価キーだけを NFC に正規化します。表示と I/O に使うパスは元の文字列を保ち、
Linux と Windows では正規化しません。正規化非依存はボリューム単位の性質であり、
macOS 上のクラウドやネットワーク越しのパスは必ずしも非依存ではありません。
サムネイルキャッシュはバックエンド ID と安定 ID もキーに含めるため、正規化後に
同一文字列になる異なるリモートオブジェクトが同じ画像を共有しません。
ディレクトリスナップショットの主キーもバックエンド ID と安定 ID を含むため、
表示パスの等価性だけで行が統合されることはありません。

このマーカーは参照の複製とディレクトリキャッシュでも保持し、マーカーのない古い
キャッシュはスキーマ更新で再構築します。保留ジョブへの保存前にも検査し、再起動で
表示文字列を操作アドレスと誤認しないようにします。ローカルのディレクトリミラー検証は
`OsString` の名前をキーにして、異なるネイティブ名をまとめません。文字列キーを使う
バックエンド間の検証や再帰転送は、表現できないローカル名を検出した時点で拒否します。

### サムネイル

1. グリッド表示のとき、見えている範囲とその前後（先読み）の項目を候補にします。
2. 両ペインの表示・先読み範囲だけを対象に、パスと版ごとに重複を除き、「表示中 → 近く → 背景」の順に並べます。動画は見えているものだけ、RAW・新しい画像形式・PDF・動画は後回しにします。
3. `ThumbnailPipeline` が形式ごとに処理します。

| 形式 | 方法 |
|---|---|
| JPEG | EXIF の埋め込みサムネイルを使い、なければ DCT の縮小デコード |
| PNG・GIF・BMP・WebP・TIFF・ICO | `image` クレートで縮小 |
| AVIF・HEIF・JPEG 2000・JPEG XR・JPEG XL | 専用のデコーダ。対応できない変種は OS の機能（macOS は ImageIO、Windows は WIC） |
| RAW | コンテナ（TIFF・BigTIFF・CR3 の BMFF・RAF・X3F）を解析して埋め込みプレビューを取り出す。RAW データ自体はデコードしない |
| 動画 | FFmpeg で最初のキーフレーム |
| PDF | 1 ページ目（macOS は CoreGraphics、ほかは pdfium） |

リモート動画と macOS 以外のリモート PDF は、バックエンドが範囲読み取りに対応し、現在のファイルサイズが分かる場合、FFmpeg または PDFium のシークと読み込みをオンデマンドの範囲要求に変換します（256 KiB 単位の窓を最大 8 個キャッシュ）。キャッシュ済みメタデータのサイズはデコード前に再取得します。範囲読み取りに対応しないか、現在のサイズを確認できない場合は、全体を一時ファイルにダウンロードしてから処理します。範囲要求自体が失敗した場合は、全体をダウンロードせず、読み取りエラーを返します。macOS のリモート PDF は全体をダウンロードします。

動画・PDF のサムネイル生成と再生時間・ページ数の取得、静止画のフォールバック処理（FFmpeg、ImageIO、WIC）は、読み取り可否を確認後、同じ実行ファイルの子プロセスで 1 件ずつ行います。標準入出力で要求と結果を渡し、キャンセルまたはタイムアウト（`IRIS_MEDIA_TIMEOUT_SECS`、正の整数、既定 30 秒）で子を終了します。障害の分離であり、アクセス権限を制限するサンドボックスではありません。リモートの範囲読み取りは親プロセスが担当し、子が要求した位置に応じて対象ファイルの 256 KiB 単位のデータだけを返します。子はシーク時に読み取り済みの範囲を再利用します。

異常終了した子の再起動を防ぐため、セッション内でローカルパス、または範囲読み取り時のバックエンド ID とオブジェクト ID に対し、サイズと更新日時・ETag を記録します。リモートでは最新の更新日時か ETag が得られた場合のみ記録し、通信遅延でも起きるタイムアウトは記録しません。

画像・RAW では、原本がヘッダー読み取り範囲に収まると分かっている場合を除き、対応バックエンドのサムネイルを先に試します。OneDrive は要求の長辺が 1〜176 ピクセルなら Graph の `medium` を取得します。バックエンドは受信量に上限を設け、符号化されたバイト列だけを返します。`thumb-preview` の `decode_direct` が JPEG・PNG・WebP を`settings.json` の `direct_thumbnail` から実行時に保持した上限（既定は幅・高さ各 512 ピクセル、`image` の `max_alloc` は 8 MiB）でデコードし、縮小後の実寸から結果を作ります。未対応の場合や画像を利用できない場合は上表の処理に戻り、キャンセルや通信エラーでは原本を読みません。

pCloud の `getthumb` にも通常の API 応答と同じ受信量の上限を適用しますが、直接取得は無効です。[公式ドキュメント](https://docs.pcloud.com/methods/thumbnails/getthumb.html) によると、API サーバー経由の取得は一般に保存サーバー経由より速くありません。実機で利点を確認するまでは範囲読み取りと既存のデコーダを使います。

リモート画像も、ヘッダーや埋め込みプレビューだけで足りる場合は部分読み取りを使います。ローカルの画像・一時ファイル・キャッシュを丸ごと読み込む場合は、1 ファイルごとにメモリ予算（既定 256 MiB）を上限とします。これは同時処理の合計やデコーダーの作業領域の上限ではありません。生成した画像はメモリ上のキャッシュに入り、メモリ予算を超えると古いものから捨てます。
Linux では生成前に freedesktop の共有サムネイルキャッシュ（`~/.cache/thumbnails`）も参照しますが、現在のファイル改訂と
`Thumb::URI`・`Thumb::MTime`（ある場合は `Thumb::Size` も）が一致する項目だけを使います。復号や寸法の検査に通らない項目は
無視・置換し、有効な大きな既存項目を小さな生成画像で上書きしません。

### 既知のデコーダリスク

サムネイルとプレビューのデコーダについて、上流の脆弱性報告、Iris の呼び出し経路、対応を記録します。Iris では PoC を再現しておらず、安全性の保証でも、広範なセキュリティレビューでもありません。

FFmpeg（動画と一部の静止画のフォールバック）の範囲は `packaging/linux/ffmpeg.json` と各プラットフォームの `ffmpeg-README.md` に記録しています。以下はそれらとは異なり、ソースに静的リンクされるデコーダです。

#### JPEG 2000（pure-Rust openjpeg2-pure-rs 0.1.1）

`crates/thumb-preview` は `openjpeg2-pure-rs` 0.1.1（BSD-2-Clause、クレート名 `openjp2`）で JPEG 2000 を復号します。C ソースのコンパイルや静的リンクは行いません。`jpeg2k` 0.11.0 は対照用フィクスチャ生成の dev-dependency としてのみ残り、`openjp2` 0.7.2 と `openjp2-ctypes` 0.7.2 とともに crates.io のチェックサムで固定します。リポジトリ内のコピーや Cargo パッチは残していません。`modern_image::detect` が JP2/J2K のシグネチャを `decode_jpeg2000` に振り分けます。`decode_jpeg2000` は `openjp2::Decoder` を呼ぶ前に、Iris 側の純 Rust ガードで TLM/SOT の一貫性を検査し、復号後の色空間も Iris が変換できるものだけを受け付けます。

以前の C デコーダ経路（OpenJPEG 2.5.3）には CVE-2025-54874 と OSV-2025-219 / GHSA-78g4-xqwv-q3g8 のヒープ領域外書き込みが報告されていました。純 Rust の `openjpeg2-pure-rs` 0.1.1 はこれら上流 C コードを含まないため、これらの報告は現行の経路に直接は当てはまりません。Iris ではいずれの PoC も再現していません。これは安全性の保証ではありません。

`j2k_tlm_sot_consistent` は JP2 の `jp2c` ペイロードまたは生の J2K バイト列から TLM と SOT だけを読み、Psot でタイルデータ部分を飛ばして、同じタイルの TLM エントリ数以上の TPsot をデコーダ呼び出し前に拒否します。Psot が 0 の最終 tile-part でも SOD までヘッダーを読み、終端 EOC を確認します。TLM のない入力は従来どおりデコーダに渡しますが、ST=3 や不正なエントリ列など TLM が不正な入力は比較を諦めずに拒否します。マーカー長が不正な場合や EOC なしで入力が終わる場合も拒否します。`scripts/test-jpeg2k-route.py` はリポジトリ内にコピーやパッチが残っていないことと、依存がチェックサム付きの crates.io 版の純 Rust クレートであることを確認します。これは限定的な入力ガードの記録であり、安全性の保証やリリース判断ではありません。

### リリースパッケージの第三者通知

各 Linux、macOS、Windows パッケージの `THIRD-PARTY-NOTICES.txt` は、対象を指定した
Cargo 解決グラフのランタイム依存から生成します。Cargo が同梱するライセンス本文と
`NOTICE` / `COPYRIGHT` / `CREDITS` を収集し、ファイルがない依存には公開版の Cargo
チェックサムと、公開版が記録している場合は上流コミット、さらに固定した上流ライセンス
ファイルのコミットと SHA-256、および同梱した本文バイト列を結び付けた明示的な解決を使います。上流ファイルが公開版のコミットより後の
場合は `crates.json` にその理由を記録しますが、このハッシュ検証だけで適用範囲の
法的判断を代替するものではありません。Cargo author 欄は著作権通知の根拠にしません。

クレート内の別著作物（mimalloc 本体、Unicode 表、ring の同梱コード、Wayland プロトコル）は
`scripts/release-policy.json` の `cargo_embedded_notices` に版・相対パス・SHA-256 を指定し、
リンク対象のパッケージから本文を取り出します。依存更新時には実際の組み込み対象を再確認します。
`libm` は MIT 許諾と由来を含む `LICENSE.txt` 全文に加えて、数学関数のソース冒頭の通知を
`header_lines` で指定した行数だけ取り出し、同じ通知は代表ファイルから一度だけ収録します。
テストデータやビルド専用ツールのライセンスは再帰的に集めません。

CI とリリースでは `.github/actions/install-cargo-about` で同じ版の配布バイナリを使います。
固定したインストーラーの SHA-256 と照合し、未対応の環境で別の取得方法には切り替えません。
解決済みクレートに設定済みの相対パスで本文が含まれる場合は、そのパッケージファイルを
正確な SHA-256 と公開コミットで検証して使います。ない例外だけ、上流本文の正確なバイト列を
`packaging/third-party-notices/licenses/<SHA-256>.txt` に同梱します。`cargo-about` は `--offline`
でパッケージファイルとローカル固定本文を参照し、ネットワーク取得への後退を示す HTTP エラーが
報告されたカタログは採用しません。選択した本文を確認できなければ配布を止めます。
`cargo-about` は旧形式の `/` を ` OR ` に置換します。監査側は許可した旧形式だけを変換し、
空白を整えてからパッケージごとに宣言と照合します。
`cargo-about` は同じ本文をまとめ、代表のファイルパスを一つだけ返します。
そのパスはリンク対象外の依存のものかもしれないため、参照しません。通常のスキャンは
各クレートの直下に限り、リンク対象ごとにライセンスファイルのバイト列か固定済みの
上流本文と照合してから、同一本文をまとめて掲載します。本文の出典が確認できない場合は、
該当するパッケージ名と版をまとめて報告し、出力せずに停止します。
`cargo-about` が Apache-2.0 の標準本文だけを返した場合は、各パッケージの実ファイルを照合し直します。
条文の空白と冒頭 URL の http/https の違いは照合時のみ吸収し、出荷時は原文を保持します。
短い許諾文は `scripts/release-policy.json` で版とハッシュを固定し、同じ対象にリンクする依存の完全な条文と一緒に掲載します。
`dpi` は `std` 有効時のみ MIT の数学コードを含まないため、生成時のランタイム依存ツリーと監査時のグラフで `required_feature` を確認して Apache-2.0 の本文を使います。
`guillotiere` は選択可能な MIT の同梱原文を固定して使います。
標準 SPDX 本文を使う例外は、Cargo の宣言が正確に `CC0-1.0` または `WTFPL` の
パブリック・ドメイン宣言に一致する場合だけです。根拠となるライセンス本文や
著作権・NOTICE 情報を確立できない依存は、名前を示してその対象の生成を拒否します。
macOS の objc2 フレームワーク 0.3.2 のうち三重ライセンスのもの（AppKit を除く）は、公開版の宣言と同じコミットの
`LICENSE.md` に基づき Apache-2.0 を選びます。後から追加された上流ファイルは条文の出典です。
`cargo-about` はクレート名単位で解決を適用するため、同名の別バージョンにも一致する根拠が必要です。
`objc2-app-kit` は 0.2.2 と 0.3.2 に共通の MIT を選びます。objc2 系の MIT 通知は、
Steven Sheldon の `LICENSE.txt`（上流の cfb19922 でライセンス解説に置き換え）と
Mads Marquart の `LICENSE-MIT.txt` の両方を版ごとに照合します。前者にはリンク対象の
`objc` 0.2.7 が同梱する同一バイト列を使い、どちらかが欠ければ出荷を拒否します。
手動で保持する通知本文は Cargo から導けない同梱フォントだけで、Noto Sans CJK JP
サブセットの SIL OFL 1.1 と、48 グリフの Material Symbols Outlined サブセットの
Apache-2.0 本文を `packaging/third-party-notices/assets.json` と SHA-256 で固定します。

通知の出荷先は Linux `Iris.AppDir/usr/share/doc/iris/THIRD-PARTY-NOTICES.txt`、macOS
`Iris.app/Contents/Resources/THIRD-PARTY-NOTICES.txt`、Windows
`Iris/THIRD-PARTY-NOTICES.txt` です。リリース監査は生成マニフェストとステージ済み
ファイルのパス、サイズ、SHA-256 を結び付けます。FFmpeg のビルド証拠ディレクトリは
FFmpeg/PDFium の資料だけを保持し、Iris の Rust やフォント通知を重複して格納しません。

`crates/paste-compat` の背後で使う `pastey` 0.1.1 はビルド時に動作する proc macro で、ランタイム成果物には同梱されません。

#### PDFium（chromium/8138）

PDF のサムネイル生成では、macOS は CoreGraphics、Linux などは動的に読み込んだ PDFium を使います。Iris は PDFium をブラウザーのサンドボックスなしでプロセス内から FFI で呼び出すため、缺陷が存在する場合に影響を受けるのは Iris プロセス自体です。

CVE-2026-130976 について、初期の外部要約は `cpdf_nametree.cpp` の NameTree /Limits と注釈リンクの use-after-free を指し、Chrome 158.0.8127.36 の安定版出荷日を根拠に Iris の `chromium/8138` ピンが修正前と判断していました。一次情報の再確認により、この判断は取り消されています。修正は Bug 574302978 の `c9a34bc1d8b93531cfaa0a0ab3c2c8519d6270bb`（2026-10-16 ランド、`fxjs/xfa/cfxjse_formcalc_context.cpp` と `fxjs/xfa/cfxjse_class.cpp`）で、FormCalc/V8 のバインディング解除に関するものです。このコミットは `chromium/8138` ブランチの祖先であり、bblanchon/pdfium-binaries の 159.0.8138.0 release は `chromium/8138` ブランチからビルドされたと明記しています。したがって出荷ピンはソースの系譜上この修正を含み、この CVE を理由としたピン更新やリリース保留は発生しません。2026-11-12 は Chrome 安定版への配信日であり、PDFium へのランド日ではありません。

これはソースの系譜による判定であり、配布アーカイブのシンボルや機械語の確認、Iris での再現、実行時に読み込まれたライブラリの属性特定、脆弱性の適用性評価ではありません。ほかの一般的なリリース保留や parity の未解決はこの記述では解除されません。

160.0.8179.0（`chromium/8179`、ソースコミット `02feff9f75486f5caac18147db45087b6ffbbec6`）は通常の依存更新候補としてのみ検証しています。CVE-2026-130976 の修正は出荷ピンに既に含まれるため、8179 はこの CVE の修正ではありません。GitHub API が報告するゲート対象アセットは `pdfium-linux-x64.tgz` 3,953,118 bytes / `b4766a6bf2856efbcc6c3cc7d6ae9022bdc6bb36ddc1acdd92d1f1873f773f4b`、`pdfium-linux-arm64.tgz` 3,819,293 bytes / `18bb6d568257b28d14f6c3b8bfb48caf73d4615b319ca4d43b424c2a03431d9f`、`pdfium-win-x64.tgz` 4,046,589 bytes / `836a77c9053f624839c66010cddea7b675628a36b8831d2330178bb169d241b6`、`pdfium-attestation.json` 18,083 bytes / `f9d4bb0be84c30c98b98b2550ed2f81efc4024cd172511a5e786163c9ae8deb6` です。出荷ピンは `chromium/8138` のままで、これはリリース準備が整ったという意味ではありません。

正確なリビジョンの CI は、`IRIS_PDFIUM_PROFILE=8179` のオプトイン staging 経路で 8179 候補を取得し、本番と同じサイズ・SHA-256・attestation（`gh attestation verify`）ゲートと、ステージしたライブラリを配置した環境でのネイティブ PDF プレビュー・スモークテストで検証します。スモークテストは PNG/JPEG 出力と寸法に加え、`IRIS_PDFIUM_REQUIRE_LIBRARY` で指定したステージ済みライブラリが実際に読み込まれたことを確認します。Linux と Windows の両候補スモークは、一致する `PREVIEW_PDFIUM_RUNTIME` 記録がなければ失敗します。通常のローダーのフォールバックは変更しません。この検証は旧ビルドとの同等性（parity）やリリース準備の完了を意味するものではありません。

`chromium/8193` は別の未出荷候補です。出荷設定とは独立した[手動の PDF プレビュー互換性ゲート](development.md#pdfium-8193-候補の検証)で検証します。

Windows x64 でも、CI の Windows ランナー呼び出しに限り `scripts/windows-pdfium-candidate.py` によるオプトイン検証を行います。このヘルパーは 4,046,589 bytes / sha256 `836a77c9053f624839c66010cddea7b675628a36b8831d2330178bb169d241b6` のアセットと 18,083 bytes / sha256 `f9d4bb0be84c30c98b98b2550ed2f81efc4024cd172511a5e786163c9ae8deb6` の attestation バンドルに対して本番と同じサイズ・SHA-256・`gh attestation verify` ゲートを通し、隔離した候補ディレクトリでビルド済み `preview_corpus_smoke.exe` を使うネイティブ PDF プレビューのスモークテストを実行し、`IRIS_PDFIUM_REQUIRE_LIBRARY` でステージ済み候補だけを読み込むよう制限して属性を確認します。出荷ピンは `chromium/8138` のままで、これは通常の依存更新候補の検証であり、旧ビルドとの同等性（parity）やリリース準備の完了を意味するものではありません。

### コピーと移動

1. 貼り付けやドラッグ&ドロップでファイルの一覧（保留中の操作）を作り、ジョブとして `jobstore` に保存します。
2. 同名のファイルがあれば確認ダイアログを出します（上書き・スキップ・名前を変える、以降も同じ選択）。
3. ファイルごとに転送方式を選びます。

| 状況 | コピー | 移動 |
|---|---|---|
| 同じファイルシステム | クローン（APFS・Btrfs・XFS の reflink）。だめなら通常のコピー | 名前の変更 |
| 同じストレージのサーバー上 | サーバー側コピー（SMB、S3 の単一コピーとバージョン固定コピー）。バージョンのない大きな S3 オブジェクトは単一 GET で中継 | サーバー側コピー → 検証 → 元を削除 |
| それ以外 | クライアントが読んで書く（大きいファイルは範囲を分けて並列） | クライアント経由のコピー → 検証 → 条件付きで元を削除 |

4. マウント済みの SMB/NFS 共有と別のローカルディスクの間では、有効な SFTP マッピングがあれば通常ファイルの転送経路だけを SSH に切り替えます。競合判定と公開はファイルごとにマウント経由で行い、転送開始後の失敗は別経路で再試行しません。

   - **共有からのコピー**: LSTAT でサイズと秒単位の更新日時を照合し、並列に読み取ったデータをオフセット順に渡します。内容の一致までは保証しません。
   - **共有への送信**: マウント側で確保した空の一時ファイルを SFTP で切り詰めずに開きます。マウント経由で乱数を書き、SSH ハンドルから読み戻して照合します。乱数部分をマウント側で切り落とし、FSTAT で残りの長さを確認します。大きなコピーでは先頭の書き込み 1 回分の空きを残し、ゼロへの切り詰めによる終了時の書き戻しを避けます。先頭から並列に書き込み、全応答・最終サイズ・CLOSE の成功を確認します。移動では書き込みハンドルでの同期も必須で、`fsync@openssh.com` v1 がなければ送信前にマウント経由に切り替えます。

   Linux・macOS の異なるファイルシステム間の通常ファイル移動は新規作成に限ります。公開先の同一性、元ファイルの変更時刻（ctime）、キャンセル状態を再確認してから元ファイルを同じファイルシステムのゴミ箱へ移します。確認後の外部変更は排除できません。

   - **共有からの移動**: 自分が所有し他者が書き込めないディレクトリで乱数名のハードリンクを作り、元の inode を SFTP で開いてからリンクを削除します。キャンセル時も元の inode を保持し、ブロッキング処理用のスレッドでリンクの同一性を確認して削除します。開けなければ通常名で SSH を試さず、マウント上で保持する元ファイルを読みます。どちらも受信データと一時ファイルの BLAKE3 を比較します。
   - **共有への移動**: 先頭から書き込み成功が連続する範囲を同じ SSH ハンドルで順次読み戻し、後続の送信中に元ファイルと全バイトを比較します。転送と比較には独立した読み取り位置を使います。比較完了時のマウント側の識別子・サイズ・mtime・ctime が公開準備時にも一致する場合だけ結果を採用し、それ以外は保持した元ファイルと一時ファイルを再照合します。

5. 移動では、コピー後に検証（サイズ・日時・ETag、必要ならハッシュ）が通ってから元を削除します。
6. ジョブにはファイル単位の状態と実際の保存先を記録します。進捗表示のためのバイト数はメモリ上だけで集計し、保存時にフォルダー全体のサイズを事前計算しません。ウィンドウごとに OS のファイルロックでジョブ ID の範囲を確保し、他のウィンドウが所有中のジョブは復旧しません。ロックファイルは同時利用数に応じて再利用し、書き込み終了後にロックを解放します。次回起動時は接続の復元を待たず、中断したジョブを一時停止状態で表示します。利用者が再開を選ぶたびに、未処理の項目について保存済みの接続先と現在の経路の一致、ローカルの転送元と転送先フォルダーの存在をワーカーで確認します。復旧用コピーを残す Move では再度確認を求めます。再開時は検証済みのチャンクを再利用できます。メモリ上や一時的な SQLite データベースで動作する場合、中継コピーは毎回新しい一時ファイルへの範囲書き込みか通常のストリーム転送を使い、以前の一時ファイルや multipart upload を引き継ぎません。

`jobstore` の初期化とスキーマ移行は書き込み側だけが行います。ファイルの場合は読み取り専用の接続を開き、`user_version` の確認からジョブとタスクの取得まで、同じコミット済みスナップショットを参照します。ファイルがない場合やバージョンが異なる場合はエラーを返します。メモリ上や一時的なデータベースでは、書き込み側の接続で読み取ります。

Move を実行できるのは、転送元が強い ETag と条件付き削除を提供するか、転送元を不変に固定できる場合だけです。LocalFS はパス指定の削除をコピー済みのファイルに結び付けられないため、バックエンド間の Move はコピー前に拒否します。同じバックエンド内の名前変更、通常のコピー、明示的な削除は利用できます。

Windows のマッピング付き共有との複数移動は、未確認の残りをメモリだけに置き、各ジョブの完了後に次の 1 件を通常の競合判定・確認に渡します。キャンセル時は残りを破棄します。

Windows でローカル NTFS から別の NTFS または SFTP マッピング付き共有ドライブへ通常ファイル 1 件を移動する場合は、保持付き
Move を使います。Iris は転送元を固定し、宛先を予約してから、転送元・宛先と転送元脇に作る新しい非公開の回復フォルダを示して確認を求め、
上書きせずにコピーして宛先を検証した後、原本を転送元脇のそのフォルダに残して移動をジャーナルに記録します。再試行では改めて確認を求め、
通常のコピー削除には切り替えません。保持した原本の削除は
Move 記録上の確認付きの破棄操作として別に行い、フォルダ・リンク・複数ファイル・他バックエンドは上記のとおり拒否します。

S3 の上書き以外の書き込みは、候補名を選ぶ HEAD だけに頼らず、最終要求にも
`If-None-Match: *` を付けます。`Rename` は、バッファー済み PUT・バッファー済み
multipart・サーバー側コピーで 412 を受けたとき、最大 3 回まで空き名を選び直します。
条件付き PUT と再生可能な multipart の完了が 409 を受けたときも、最大 3 回再試行します。
multipart では失敗した upload を中止し、新しい upload で全パーツをやり直します。
再生できるのはバッファー済み書き込みとバージョン固定コピーです。消費済みストリーム、
セッションだけの完了 API、単一の CopyObject は 409 を再試行しません。
どの再試行でも条件ヘッダーを外さず、`Overwrite` だけは無条件です。
カスタム S3 エンドポイントの非上書き操作は、条件付き書き込みを使えると利用者が
確認するまで無効です。

pCloud の制御 API は要求ごとに 30 秒で期限切れになり、接続確立は 10 秒で打ち切ります。ファイルのアップロード／ダウンロードには総所要時間の上限を設けず、ダウンロードの受信とアップロードの送信元読み出しが進むたびにアイドル期限を更新します。アイドル期限は `connections.json` の pCloud アカウントごとの `transfer_idle_timeout_secs`（正の秒数、既定値 30）です。停止した転送またはアップロード応答待ちはタイムアウトし、転送キャンセルは進行中の要求も中断します。旧形式でこの項目がない接続設定には既定値を使います。

pCloud の `listfolder` は全項目を含む `metadata.contents` を返し、公式 API にはページ指定がありません。リスト応答は `connections.json` のアカウントごとの `max_list_folder_json_bytes`（正のバイト数、既定値 16 MiB）でストリーム読み取りを制限します。非常に大きいフォルダーではこの値を調整できます。その他の pCloud JSON 応答（アップロード応答を含む）は 4 MiB で制限します。設定に項目がない旧接続には既定値を使います。

同時に動かす転送の数は、ストレージの種類ごとの実績（転送速度）に応じて調整します。

### SMB クライアント

`SmbConnectionActor` が 1 本の TCP 接続を持ち、複数の要求を並行して送ります（メッセージ ID で応答を振り分け、クレジットを管理します）。まとめ送り（compound）で「開く → 読む／設定する → 閉じる」を 1 往復にし、署名（HMAC-SHA256・AES-CMAC）と暗号化（AES-CCM・AES-GCM）、SMB 3.1.1 の事前認証ハッシュにも対応しています。
サーバーが `STATUS_PENDING` の中間応答を `AsyncId`
付きで返すと、要求はメッセージ ID にひも付いたまま保留になり、検証済みの中間応答ごとに要求期限を延長します（MS-SMB2
3.2.5.1.5）。暗号化セッションでは中間応答も暗号化されるため、変換なしの中間応答は拒否します（fail-closed）。

要求の期限はキューへの受付待ちから始まり、キュー内・クレジット待ち・送信・応答待ちを含みます。`SmbActorConfig::default()` は期限 30 秒、未送信キュー 256 件です。`SmbConnectionActor::spawn_with_config` またはバックエンドの `SmbConnectionConfig.actor` で変更できます。キュー容量はクレジット待ちの先頭を含む未送信要求の総数で、送信済み要求やバイト数の上限ではありません。期限切れ・呼び出し元がキャンセルした未送信要求は除去し、生きている要求同士の FIFO 順を保ちます。

ディレクトリ一覧のポリシーは UI 設定ではなく `SmbConnectionConfig.listing` (`SmbListingConfig`) にあります。既定値はページ 100 件、保持カーソル最大 64 個、アイドル期限 30 秒です。ページ件数と最大数は非ゼロ、アイドル期限 0 は即時失効を意味します。各カーソルは同じ接続世代と OPEN 済みディレクトリを保持し、QUERY_DIRECTORY をページ要求に応じて送り、応答の余りを次ページへ残します。数値オフセットや `file_index` による再開ではありません。カーソルはアダプター専用の一回限りの不透明トークンで、別ディレクトリ・別世代・再利用・期限切れを拒否します。期限切れは次の一覧要求で回収し、上限時は最も古いものを回収します。回収・EOF・エラー時は CLOSE を試みます。最後のページが指定件数ちょうどなら、EOF 確認のため次のページが空になる場合があります。アダプター破棄、OPEN／ページ取得／CLOSE のキャンセル、または CLOSE 失敗時は同期的に世代を停止し、失われたハンドルや曖昧な継続を再利用しません。継続ページを新しい世代で再接続・再開することはありません。stat は親の列挙をせず、子の正確なパスを read-attributes アクセスで OPEN（ファイル／ディレクトリ制約なし）して CLOSE し、その応答メタデータを返します。

送信済み要求の期限切れ、送信の失敗・期限切れでは、応答とクレジットの所有関係が不確かな接続を再利用せず停止します。送信後に呼び出し元がキャンセルしても、応答の検証は期限まで続けます。`SmbPool` の無効化・置換は世代の actor を停止するため、古い actor のクローンが残っていても TCP 接続を保持しません。新しい世代への遅れた旧世代の無効化は影響せず、再接続は認証・署名・暗号化の交渉をやり直します。

### 検索とフィルタ

フォルダ内のフィルタは、表示中の一覧に名前（あいまい一致）・種類・サイズ・日付・カメラ・レンズ・GPS の条件をかけます。サブフォルダの再帰検索では、ファイルを走査しながら件数を制限したキューを通じて絞り込み、結果を少しずつ画面に送ります。PDF の本文検索は、検索ごとに各 PDF の本文を一度だけ抽出して照合します。抜粋と不完全な走査の注釈は検索中の結果にのみ付け、ディスクには保存しません。

## 保存するデータ

| データ | 形式 | 版が異なるとき |
|---|---|---|
| 設定 | JSON（`schema_version` 付き） | 退避して初期値で起動し、通知する |
| キャッシュ索引 | SQLite（`user_version`） | 全テーブルを作り直す |
| 転送ジョブ・移動元の復旧情報 | SQLite（`user_version`） | データを残したまま開くのを拒否する |
| パスワード・トークン | OS の資格情報ストア | — |

転送ジョブの同一版内でのテーブルや列の追加は、未完了のアップロードや移動元の復旧情報を残して行います。

## Owned range-write staging

Local range copies size their private file once and check its length before each
range write and installation. They never resize a truncated file to fill missing
ranges with zeroes or write to the public destination before installation. A blocking
worker checks cancellation after stage preparation (including sync for persistent
stages) before installation. Recovery of an existing install stays read-only. For a
journaled transfer, the job store records a session before creating its private
sibling staging directory. The session binds the job and entry, source backend,
object and version (ETag or modification-time/size), destination backend and object,
and range layout. Sources without a version identity and non-journaled copies use
fresh attempt-local staging without range reuse. Native staging paths are journaled
as lossless opaque locators, not Unicode display paths.

An OS file lock excludes concurrent session owners, including across processes.
Restart opens existing staging only and checks its manifest, file identity, length,
and binding. A completed range is reused only when its row names this session and
its checksum matches bytes read from this owned file. Before any range write or
installation, the stage's stable OS identity (Unix device/inode or Windows file
identity) is durably CAS-bound to the exact journal session. A nullable additive
field lets older sessions establish this proof only through normal stage validation.
Legacy or stale range rows are not reused. Missing or incomplete owned staging
without installation proof is discarded with its chunk rows and restarted fresh.
Cleanup requires the exact intent binding and an exclusive lock; replaced data,
mismatched bindings and live owners fail closed. Creation durably records immutable
intent before data and its file identity, so interrupted creation is recoverable.
Parallel source range reads and per-range retries remain active for missing ranges.
Before installation, the journal must contain the exact complete range set for the
session, with completed checksums. The store validates it, then advances a per-session
barrier generation in a SQLite transaction with `synchronous=FULL`; this actual row
change forces a WAL commit that syncs earlier checksum writes made under `NORMAL`.
Ordinary job writes retain `NORMAL`, and a failed durability barrier prevents
installation.

Cancellation of the transfer control or a dropped transfer future retains the
session for restart; outstanding filesystem work retains its lock until finished.
Transport/authentication errors, storage exhaustion and internal errors also retain
it. Successful atomic no-replace installation and definitive conflict, unsupported,
missing-source or permission failures remove staging and session/chunk rows.
Explicit session abandonment and job deletion also remove owned staging before
removing its journal; a live owner or identity mismatch refuses cleanup and keeps
the journal for diagnosis. Marking a job completed or canceled cleans remaining sessions.
Finished jobs cannot resume. The journal records completion or cancellation before
cleanup and removes the job once no range stage or multipart upload needs its
identity. A cancellation token alone does not delete a job.
If installation was interrupted after moving staging, missing stage data or metadata
permits read-only recovery only when the final path opens as the journal's exact
recorded OS file identity. Path, length, timestamps and matching bytes alone never
prove ownership. The source/session binding and every completed chunk checksum must
still verify; incomplete journals fail closed without writes. Completion rechecks
the final identity and does not install again. Jobstore cleanup owns stage removal
and retains the durable proof until session/chunk cleanup commits, including across
interrupted filesystem cleanup. No recovery path overwrites or deletes the public
destination; move still verifies the recovered copy before deleting its source.

Copy-delete moves from S3 pin the selected object's non-null `VersionId` before
writing. This is supported only on the default AWS endpoint. Source HEAD and GET
(including range reads) address that version. Same-bucket Copy keeps the one-call
CopyObject path for listed sources at or below 5 GB. The size hint is advisory;
a stale small hint keeps CopyObject and its error is not retried as multipart.
AWS documents the over-5-GB rejection under `InvalidRequest`, which also covers
unrelated causes; its error `Message` is for humans, not a stable typed subcode.
CopyObject can also return errors inside HTTP 200 responses. Iris therefore
preserves the CopyObject error instead of risking a fallback ([AWS error codes](https://docs.aws.amazon.com/AmazonS3/latest/developerguide/ErrorResponses.html),
[CopyObject API](https://docs.aws.amazon.com/AmazonS3/latest/API/API_CopyObject.html)).
For a listed-small copy rejected with HTTP 400 on the default AWS endpoint, Iris
surfaces localized guidance to refresh the source listing and reselect the item;
it does not infer that size caused the rejection. HTTP 200 errors and transport
failures keep their generic error guidance. Large or size-unknown copies HEAD the
source before writing. If HEAD finds a small source, ordinary CopyObject remains
unpinned; only copy-delete Moves carry a captured version through CopyObject. Custom endpoints retain the
CopyObject route.

Above 5 GB, a non-null `VersionId` selects server-side multipart copy. Each
`UploadPartCopy` names that version and an inclusive byte range, and its response
must identify the same source version. AWS allows 10,000 parts of up to 5 GiB, but
its 50 TB object maximum is lower than that 48.8 TiB part-arithmetic total; Iris
uses the smaller object cap ([multipart limits](https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html),
[object limit](https://docs.aws.amazon.com/AmazonS3/latest/userguide/download-objects.html)).
Without a non-null version, ordinary Copy relays a single whole-object
`GetObject` response through Iris into sequential `UploadPart` requests, using
client bandwidth and normal S3 data-transfer charges where applicable. AWS returns either
the old or new object for a GET concurrent with an overwrite, never a mix
([consistency model](https://docs.aws.amazon.com/AmazonS3/latest/userguide/Welcome.html#ConsistencyModel)).
Iris does not issue range GETs or resume a partial response, and it never treats
an ETag as a revision or checksum. A same-bucket S3 Move captures the destination
`VersionId` returned by `CopyObject` or `CompleteMultipartUpload`. When both exact
versions expose valid `ChecksumType::FullObject` SHA-256 values and matching sizes,
`GetObjectAttributes` proves their bytes without downloading either object. Composite,
missing, malformed, or ambiguous checksum metadata does not qualify; Iris then reads
both exact versions and compares their SHA-256 hashes, using client bandwidth for up
to twice the object size. The Move path needs version-specific attribute/read access
to the source and copy and `HeadObject` access to the current destination key; a
permission error fails before source removal. After content verification, Iris HEADs
the live destination key and removes the pinned source only if that key still names
the copied `VersionId`. Missing, delete-marker, unversioned, superseded, or ambiguous
current state fails closed. This late check narrows but cannot eliminate a race with
a concurrent writer between the HEAD and source deletion; S3 does not provide an
atomic operation across the two keys. S3-source Moves above the 5 TB single-GET
verification limit are refused before copying; oversized or unknown-length full
GetObject responses are rejected before their streams are exposed. A retryable
destination conflict aborts the
upload and starts a fresh whole-object GET for the next attempt, which may observe
a newer current object. The route is limited to 5 TB per GET; 16 MiB stream
buffers stay bounded while part sizes grow toward a 1,000-part target, below
S3's 10,000-part protocol limit. The copy checks that the bytes consumed match
the GET length before completing the upload. One-shot `UploadPart` body requests
are not retried; a failed part aborts the upload so a later user retry starts a
new whole-object GET.

Multipart copies use user metadata and content headers from the pinned HEAD or
whole-object GET. `GetObjectTagging` reads tags before the destination upload is
created, and missing or incomplete metadata or tags stop the copy. Tags can
change independently, so for a versionless object this separate read does not
promise an atomic snapshot of the tags and bytes. Part ETags are opaque tokens
used to complete the destination upload. Non-overwrite completion stays
conditional; a conflict on a streamed copy aborts the upload before a fresh GET
attempt. Failed uploads are aborted on a best-effort basis, including
when their copy future is dropped. If the create response is lost or the process
exits, S3 lifecycle rules can clean up incomplete uploads. For journaled multipart transfers, Iris gives outstanding
mutations a grace period after cancellation (`RetryPolicy::multipart_grace`,
five seconds by default), then releases local capacity even if the server never
replies. A timeout leaves the remote result uncertain. Final abort attempts
for leftover sessions use the same time limit per request. The
owning window retains the exact key and upload ID until abort succeeds or S3
reports `NoSuchUpload`, and retries at account restoration or reconnection.
This cannot recover upload IDs lost before journaling. Only the transfer
layer deletes a pinned Move source, after a full content check of the
destination. That deletion can reveal an older version at the source key.

SMB copy-delete moves pin one regular source file with `FILE_READ_DATA|DELETE` and
`ShareAccess=FILE_SHARE_READ`. While pinned, the server rejects conflicting write,
delete, or rename opens; if an existing open conflicts, acquisition fails. Reads and
`FILE_DISPOSITION_INFORMATION` use that same handle, released after every outcome;
reparse points and directories fail closed. Ambiguous handle requests retire the
connection generation.

LocalFS cannot bind path-based removal to the copied file, so its copy-delete moves
remain refused. Other copy-delete moves require either the backend's strong-ETag
conditional-trash contract or an immutable pinned-source contract; otherwise method
selection refuses the move before writing. Native rename, ordinary copy, and explicit
delete remain available.

A Windows retained upload resolves a mapped drive to its UNC share root and holds each plain destination directory through verification. Consent names the physical destination, not the drive alias. After the staged upload, Iris opens the installed file by receipt ID and denies writers and replacement through source retention. Where possible, it reads back via SSH through a temporary hard link verified against this handle. Otherwise it reads the held file through the mount. Journaled source and recovery paths still require local NTFS volume GUIDs.

In reverse, Iris requests an SFTP stream only through a random sibling hard link created on the mounted share. A read hold denies writers during link creation; Iris reacquires the deny-delete pin and validates the original and link against the still-held file ID before SSH opens it. Unsupported links or unavailable SSH use the mounted reader alone. Iris checks the installed file by ID and checksum while denying writers and replacement, rechecks the source change time, then renames the original by handle without replacement in the same share directory, appending `.iris-recovery`. On either route, releasing the pin precedes cleanup of the identified temporary link. The prompt explains manual recovery instead of Jobs: no stored network path authorizes later mutation. A lost connection may leave both copies; check both source names before retrying.

Windows retention consumes the local adapter’s live NTFS
file and ancestry handles once, without reopening the source. It checks the
entry key, backend and handle identity and pins the selected sibling directory.
Explicit setup can create one caller-named folder relative to the pinned
original parent (`NtCreateFile`,
`FILE_CREATE`), owned by the process user with a protected user-only full-access
DACL from birth. Setup verifies the exact path, identity and security on the
returned handle and returns the identity for retention. It never adopts or
changes an existing entry. This is persistent user-managed storage, not a
per-transfer temporary directory: even failed verification leaves it in place.
Retention never creates it implicitly. The journal requires distinct
parents, so the random retained name is **inside** that directory, not beside the
file. With both handles and the physical ancestry held, it waits for a durable
file-backed JobStore insert before renaming by handle without replacement.
At open and again immediately before retention, the held directory must be
owned by the process token user and have a protected DACL with exactly one
explicit full-access allow ACE for that user or OWNER RIGHTS. These checks
are observations, not locks against subsequent ACL edits. They do not protect
against existing file access, rights on the parent, privileged processes or
same-user changes. The rename preserves the original file ACL and streams;
the directory check does not make the file itself private. Lookup and restore
do not require the directory to remain private.

Errors and cancellation never trigger cleanup. Before opening either recorded
location, lookup, restore and acknowledgment require the writer’s exact sibling
layout and generated retained name under `\\?\Volume{GUID}\`. Raw names must
be valid Unicode without empty, `.` or `..` components, forward slashes, NULs
or stream selectors. Recovery walks from the volume root down, retaining and
checking plain NTFS directories and exact final spellings at each open, including
the file. Unlike configured source pinning it never probes the full parent first.
These opens still use absolute paths. They assume a stable volume namespace and
no concurrent reparse changes to retained ancestors: post-open checks cannot
rule out network access during resolution under such changes.

After restart, `locate` checks
both recorded identities (parent and file) at a candidate name; no proof does
not mean absence. Lookup is read-only. Explicit restore requires the exact
selected disk row, the generated recovery ID as the retained leaf, canonical
physical paths and matching file and directory identities. It reopens only the
held sibling’s immediate parent for insertion and rechecks the row under both
holds before a handle-relative no-replace rename, preserving late streams.
Even success leaves the record for separate explicit acknowledgment.

After restore or interruption before retention, acknowledgment pins the recorded
file under its recorded original parent and checks its exact physical GUID path.
The pin requests DELETE and shares only read, excluding other cooperating Iris
retain, restore and acknowledgment pins on that file. The caller establishes
filesystem proof and transfers it to the JobStore writer, which checks only the
exact row. The writer holds the pin through removal and releases it before
replying. A reply timeout leaves the outcome unknown, not canceled: the command
may still be queued. Drain the writer and reload the journal before acting.
Neither name is deleted.
Database operations are neither atomic with filesystem changes nor a guarantee
of their ordering across power loss.

Windows Jobs offers inspection, restore and acknowledgment independently of active jobs. Only explicit
inspection, refresh or next pages through the journal, off the UI thread. Each page
shows one record with one lookahead by recovery ID: refresh to see earlier insertions.
Quoted native paths are recorded names, not filesystem observations. Check requests a read-only probe. A single-use token binds the click and reply to the private
row snapshot; closing or paging invalidates it even when the same ID returns.
The blocking worker requires that exact file-backed row before probing either path,
shares `locate`’s retained-first identity checks, and rereads the row under the pin.
It drops the pin before returning only a point-in-time match or no verification.
Only a Recovery match offers Restore; only an Original match offers Clear record
(acknowledgment). Each prompt shows both quoted paths and requires a separate
confirmation bound to that action. Every transition rotates the token. Confirmation
starts a new blocking verification and operation off the UI thread. Hiding Jobs
discards a prompt but preserves dispatched work and its report. Navigation is locked
during execution. Either action requires a fresh Check before retry. Clear also
requires a reload: without confirmed success, the next listing first calls
`JobStore::flush` off the UI thread. An unavailable barrier prevents listing;
closing, hiding or failing a reload does not lift the requirement.
There is no automatic cleanup or restore,
private directory provisioning or production LocalFS copy-delete Move;
retention remains disconnected from transfer verification and disposition.
