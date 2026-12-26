[English](README.en.md) | **日本語**

# Iris

Rust と [iced](https://iced.rs) で作ったクロスプラットフォームのファイルマネージャーです。
ローカルディスク・NFS/SMB 共有・S3・pCloud・HTTPS WebDAV を同じ画面で扱います。
写真・RAW・動画・PDF の一覧表示とプレビューを特に速くすることを目標にしています。

## 主な機能

- **閲覧**: 2 ペイン、タブ、リスト／グリッド表示、10 万件規模の仮想スクロール、パンくず・パス入力補完
- **接続先**: ローカル、NFS マウント、SMB2/3（OS のマウントを使わない独自クライアント）、SFTP、S3、pCloud、Google Drive、OneDrive、HTTPS WebDAV。
  Google Drive の OAuth 設定、権限、制限は [日本語ガイド](docs/google-drive-ja.md) / [English guide](docs/google-drive.md)、OneDrive の接続方法は [日本語ガイド](docs/onedrive-ja.md) / [English guide](docs/onedrive.md)、WebDAV の設定、対応操作、制限は [日本語ガイド](docs/webdav-ja.md) / [English guide](docs/webdav.md)、直接 SFTP を閲覧する方法は [日本語ガイド](docs/sftp-ja.md) / [English guide](docs/sftp.md) を参照してください。
  Linux では GIO（`gio mount`・デスクトップのファイルマネージャー）でマウントした共有もボリュームに表示します
- **共有とのコピー**: SMB/NFS 共有の SFTP マッピングを有効にすると、別のローカルディスクとの通常ファイルのコピーで SSH を使えます。読み取りではサイズと更新日時だけを照合するため、SSH 側が同じファイルを指すことを確認してください。書き込みではマウント上の一時ファイルと照合してから転送し、完了後にマウント経由で公開します。マウントの競合処理の制約は変わりません。転送開始前に SSH を使えない場合と移動ではマウントを使います。
- **プレビュー**: JPEG・PNG・GIF・BMP・TIFF・WebP・ICO・AVIF・JPEG 2000・JPEG XR・JPEG XL・HEIC/HEIF、
  RAW の埋め込みプレビュー（ARW・CR3・DNG・NEF・NRW。`raw-full` では CR2・ORF・RAF・RW2・X3F も）、動画（FFmpeg）、PDF
  Linux では、ローカルと確認できるファイルシステム、および NFS/SMB/SSHFS/DAV/GIO など対応するネットワークマウントで自動プレビューを行います。Iris が種類を確認できないマウント（未確認の FUSE など）では、意図しないクラウドダウンロードを防ぐためプレビューを行いません。対応サービスには Iris の接続機能も使えます。
- **フィルタ**: 名前のあいまい一致、種類、サイズ、日付、カメラ・レンズ、GPS 範囲（地図）、PDF の本文、サブフォルダの再帰検索
- ローカルコピーや NFS 経由で上書きする場合は読み書き権限と新旧両方の一時保存領域が必要です。
  権限を維持するため既存ファイルに書き込み、失敗時は元の内容の復元を試みます。復元に失敗したら
  再試行前に転送先フォルダー内の表示された `.iris-write-…/original` を確認してください。
  異常終了すると不完全なファイルが残ることがあります。転送中は転送先を編集しないでください。
  親フォルダーへの書き込み権限が必要です。Linux と macOS では作業用フォルダーと外部から見える
  一時ファイルへの書き込みが所有者に限られている必要があります。例えば Linux の exFAT で自分の
  ユーザー ID と `umask=0022` を指定すると新規作成できますが、転送中の内容が他の人にも見える場合が
  あります。上書きには元の内容を保護するため所有者専用の作業用フォルダー（`dmask=0077`）が必要です。
  Linux・macOS の NFS では上書き時はロックと安定したファイル ID、新規作成時は
  ハードリンクが必要です。最終書き込み中の切断で復元できない場合があります。
- **ファイル操作**: コピー・移動（移動は「コピー → 検証 → 元を削除」の順）、一時停止・再開・キャンセル、
  ディスクに保存したジョブのアプリ再起動後の再開、競合時の確認、元に戻す／やり直し。
  S3 からのファイル移動は、AWS の標準エンドポイントで移動元に空でも `null` でもない `VersionId` がある場合に限ります。
  コピーを検証してからそのバージョンだけを削除するため、移動元に以前のバージョンが表示されることがあります。この操作は元に戻せません。
  同一 S3 接続内の通常 Copy は 5 GB 以下なら非固定の `CopyObject` を使います。一覧のサイズが古く、コピー元が 5 GB を超えている場合は `CopyObject` が失敗することがあります。エラーだけでは安全な multipart 再試行を判定できないため、既定 AWS エンドポイントでは一覧を更新してから再試行してください。既定 AWS エンドポイントでは、5 GB 超の Copy は非 null `VersionId` があれば AWS のオブジェクト上限である最大 50 TB までバージョン固定 multipart `UploadPartCopy` を使います（48.8 TiB のパート計算上限より小さい制限です）。VersionId がなければ最大 5 TB まで単一の全体 `GetObject` 応答を Iris 経由で multipart upload に中継します。後者はクライアントのネットワークを使い、通常の S3 データ転送料金が適用される場合があります。5 TB 超の VersionId のない Copy は失敗します。S3 からの Copy-delete Move は非 null `VersionId` が必要で、完全なバイト比較の上限である 5 TB までに制限されます。5 TB を超える S3 元の Move はコピー前に拒否します。カスタムエンドポイントの Copy は引き続き `CopyObject` の 5 GB 制限に従います。
  カスタムエンドポイント、S3 フォルダの移動、既存の Google Drive ファイルへの S3 からの上書き移動は対象外です。
  コピー元をコピー時の同一項目に結び付けて安全に削除できない場合、copy-delete の Move を拒否します（例: ローカルパスから別バックエンドへの Move、Drive をコピー元とする別バックエンドへの Move）。SMB の通常ファイル Move は読み取りと削除を同じ開いたハンドルに結び付けて行いますが、フォルダー Move は対象外です。Copy、明示的な削除、同一接続内のネイティブ Move は引き続き利用できます。
  コピー先の更新日時は元のファイルと同じになり（S3・pCloud など保持できない保存先を除く）、
  ローカルのシンボリックリンクはリンクのまま複製します。クラウドへのアップロードなどリンクを作れない場合、
  リンク先の内容をコピーせずエラーを表示します。同じフォルダー内の他の項目はすでにコピーされている場合があります。
- **Windows の移動記録**: 実行中のジョブがなくても、サイドバーの「ジョブ」→「移動記録を表示」で確認できます。
  「次へ」で次の 1 件、「更新」で先頭から再表示します。「閉じる」で個人情報を含むパスを隠せます。
  記録上のパスは引用符で囲み、エスケープして表示します（例: `\\` はバックスラッシュ 1 文字）。
  表示だけではファイルにアクセスしません。「確認」を押すと、表示中の記録とローカル NTFS 上の
  ファイルと親フォルダーの ID を照合します。移動元または復旧用の一致は確認時点の結果で、もう一方のパスや
  ファイルの内容については判断できません。確認できなくてもファイルがないとは限りません。
  「確認」だけでは変更しません。復旧用のファイルが一致した場合は「復元…」で両方のパスを確認し、
  「キャンセル」または「復元を実行」を選びます。記録と ID を再照合してから、上書きせずに移動元に戻します。
  移動元に別のファイルがある場合は、復旧用のファイルには触れず、安全に変更できる場合に限り、
  別のファイルの名前を変更してから再度「確認」して復元します。場所を空けるために削除しないでください。
  実行後はジョブを隠しても中断しません。再表示すると結果が分かります。結果が不明でも移動済みの可能性が
  あるため、再試行の前にもう一度確認してください。復元しても記録は残ります。
  「確認」で移動元が一致した場合のみ「記録を削除…」を選べます。両方のパスを確認し、「キャンセル」または
  「記録の削除を実行」を選びます。記録と移動元を再照合し、ファイルは変更せず、この復旧記録だけを完全に削除します。
  復元したファイルの名前を変更したり、移動・削除したりする前に、移動元が一致するうちに記録を削除してください。
  変更後は照合できなくなることがあります。
  更新して記録を再読み込みしてください。削除結果が不明な場合は書き込みの完了を待って表示します。
  記録が残っている場合は、再試行の前にもう一度確認してください。
  Windows では、2 つのローカル接続間で通常ファイル 1 件を移動する場合、通常の
  copy-delete 移動を使いません。Iris は先に確認を求め、移動元・移動先と、移動元の
  隣に保持した原本を置く非公開の復旧フォルダーを表示します。保持した復旧用コピーは移動先では
  なく移動元のボリュームに残るため、移動元側の空き容量を使います。確認すると、上書きせずに
  移動先へコピーして検証し、その後に原本をそのフォルダーに保持して上記の記録を残します。
  確認前のキャンセルや検証前の失敗では、原本はそのまま残ります。移動記録の
  「復旧用コピーを破棄…」は別途確認する操作で、保持した復旧用コピーを完全に削除して
  記録を消します（移動先は変更しません）。破棄するまでは「復元…」で原本を戻せます。
  保持付き移動の再試行では改めて確認を求め、通常の copy-delete 移動には切り替えません。
  この流れは、まだ存在しない NTFS の移動先への通常ファイル 1 件だけが対象で、
  フォルダー・シンボリックリンク・複数ファイルの一括移動や、他のバックエンドの移動先は
  上記の通常ルールのままです。通常のローカルコピー削除移動は引き続き無効で、
  上記の保持付き移動が1ファイルの場合の例外です。
- **その他**: コマンドパレット、ショートカットの変更、日本語／英語、ライト／ダーク
- **パターンで選択**: コマンドパレット（Ctrl+P または ⌘P）で「パターンで選択」を選び、`IMG_????.jpg` などを入力して Enter を押します。読み込み済みの表示項目の名前全体を、大文字と小文字を区別して照合します。`?` は Unicode スカラー値 1 個、`*` は 0 個以上に一致し、改行も含みます。他の文字はそのまま照合します。フィルター、並び順、フォルダーは変えず、一致した項目に選択を置き換えます。Esc、無効な入力、一致なしの場合は元の選択を維持します。

### 表示順に連番を付ける

ファイルを 2 件以上選択し、コマンドパレットの **一括名前変更** で **連番** を選びます。
初期設定では拡張子の直前に区切りなしで `01`、`02`、… が付きます。
元の名前を残すには **ベース名** を空欄にし、共通の名前に変えるにはベース名を入力します。
例えば `IMG_9321.jpg` を `01-IMG_9321.jpg` にするには、**番号を先頭に付ける** にチェックを入れ、
**区切り文字** に `-` を入力します。区切り文字は空白も含めて入力したとおりに使われます。
必要に応じて **開始** と **桁数** を調整し、プレビューで使えない名前や重複がないか確認してください。

**桁数** は負号を除いた最小桁数です。`0` にするとゼロ埋めしません。
プレビューのメモリ使用量を抑えるため、上限（既定値は 255 桁）を超える入力は切り詰めずにエラーとして表示します。
上限を変更するには、Iris を閉じて `settings.json` の最上位に `batch_rename_max_padding`（0～65535）を設定します。
ファイル名全体の長さには保存先の制限が適用されます。

## 動作環境

| OS | リリース版 |
|---|---|
| macOS 14 以降 | 標準プレビュー機能を含む |
| Linux（Wayland / X11） | 標準 feature でビルド。配布パッケージには検証済み PDFium を同梱 |
| Windows | 署名検証済み FFmpeg/PDFium を含む検証済み product stage を同梱。動画・PDF preview 有効 |

ソースビルドに使う Rust は `rust-toolchain.toml` で指定しています（1.99.0）。

### ソースから標準ビルドする場合

標準 feature は `video`・`pdf`・`raw-full` です。動画プレビューには FFmpeg の開発用ライブラリと `pkg-config` が必要です。

- macOS: `brew install ffmpeg pkg-config`
- Ubuntu: `sudo apt-get install pkg-config clang libavcodec-dev libavformat-dev libavutil-dev libavfilter-dev libavdevice-dev libswscale-dev libswresample-dev`

レポート専用の macOS FFmpeg ランタイム検証は、この通常ビルドとは別に、ソース・署名・0BSD ライセンス文書を固定した XZ Utils 5.8.4 の静的 liblzma を一時ビルドします。Homebrew/SDK の liblzma には代替せず、保持するのはサイズ制限付き JSON のみです。ソース・鍵・ライブラリ・アプリ・Cargo 作業領域は終了時に削除します。これはライセンス承認やリリース経路の変更ではありません。詳細は [ランタイム検証の入力と証拠範囲](packaging/macos/ffmpeg-README.md) を参照してください。

macOS 以外で PDF をプレビューするには、実行時に PDFium 共有ライブラリが必要です。Iris は実行ファイルの隣、インストール先の `lib/iris`（例: `/usr/lib/iris`）、作業ディレクトリ、システムのライブラリパスの順に探し、見つからない場合は PDF サムネイルを表示しません。

## リリースのダウンロードとインストール

[GitHub Releases](https://github.com/t-koba/iris/releases) から利用する OS のファイルを選び、同じリリースにある `.sha256` と照合してください。`v<version>` タグはルート `Cargo.toml` の workspace version と一致し、`main` 上のコミットを指します。公開前に全 OS の成果物、チェックサム、製品ランタイムを検証し、一部 OS だけの不完全なリリースは公開しません。

**信頼に関する重要な注意:** Iris のリリースは未署名です。macOS アプリの ad-hoc 署名は発行元を証明せず、PKG と Windows セットアップにも発行元の署名はありません。macOS アプリと PKG は公証されていません。SHA-256 はファイルの一致を確認するもので、安全性や発行元を保証しません。

インストール前の警告と安全な確認手順は [日本語リリースガイド](docs/release-ja.md) / [English release guide](docs/release.md) を参照してください。

### macOS

- `Iris-macos.zip`: 展開して `Iris.app` を `/Applications` に移動します。
- `Iris-macos.pkg`: インストーラを実行すると `Iris.app` が `/Applications` にインストールされます。

macOS 14 以降が必要です。未署名の Iris.app に対する Gatekeeper の警告は、正規リリースと SHA-256 を確認したうえで、ガイドに記載した Apple のアプリ単体の手順を使える場合があります。この手順はアプリ向けで、ブロックされた `.pkg` インストーラに適用できるとは限りません。PKG がブロックされた場合は ZIP 版を使い、マルウェアや破損を示す警告が出た場合は続行しないでください。通常のダウンロードでの Iris の実際の初回警告は未確認です。

### Linux

公式 Linux 配布物は Ubuntu 24.04 LTS（amd64）でビルド・起動テストしています。
これは最低検証環境です。他のディストリビューション／リリースでは検証していません。

- `iris_<version>_<arch>.deb`: Debian/Ubuntu 系では、ダウンロードしたファイルを指定してインストールします。

  ```bash
  sudo apt install ./iris_<version>_<arch>.deb
  ```

  削除する場合は `sudo apt remove iris` を実行します。`.deb` はリンクされた共有ライブラリに加え、実行時に読み込まれる X11 キーボードライブラリ `libxkbcommon-x11-0` も依存関係として宣言します。
- `Iris-linux-appdir.tar.gz`: 展開後、`Iris.AppDir/AppRun` を実行します。これは AppDir のアーカイブであり、AppImage ではありません。ホスト側の共有ライブラリが必要です。依存パッケージ一覧は `Iris.AppDir/usr/share/doc/iris/system-dependencies.txt` にあり、Debian/Ubuntu の X11 では `sudo apt install libxkbcommon-x11-0` で追加する `libxkbcommon-x11-0` も必要です。

Linux のリリースビルドは、PDF プレビュー用 PDFium 共有ライブラリ（現在の固定バージョンは 159.0.8138.0）とライセンス文書を同梱する設定です。AppDir では `Iris.AppDir/usr/lib/iris/libpdfium.so`、`.deb` では `/usr/lib/iris/libpdfium.so` に配置され、Iris は実行ファイルの隣、インストール先の `lib/iris`、作業ディレクトリ、システムのライブラリパスの順に探します。

### Windows

- `Iris-windows.zip`: 展開して `Iris.exe` を実行します。
- `Iris-windows-setup.exe`: 管理者権限なしのユーザー単位で `%LOCALAPPDATA%\Programs\Iris` にインストールします。スタートメニューに登録され、インストーラでデスクトップショートカットも選べます。アンインストールは Windows のアプリ一覧から行えます。

Windows 版は x64 のみです。ZIP 版とセットアップ版のどちらにも、Microsoft がサポートする **Visual C++ Redistributable for Visual Studio 2015–2022 (x64)** が必要です。Iris はこれを同梱・ダウンロードしません。必要なランタイム DLL が一つでもない場合、セットアップはインストールを中止します。Microsoft の[再頒布の案内](https://learn.microsoft.com/en-us/cpp/windows/redistributing-visual-cpp-files?view=msvc-170)と[最新のサポート対象パッケージ](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist?view=msvc-170)を参照してください。詳しくは [日本語ガイド](docs/release-ja.md#windows) / [English guide](docs/release.md#windows) を参照してください。

Windows では未署名の配布物に対し SmartScreen が未認識アプリとして警告することがあります。警告に `More info` / `Run anyway` が表示された場合でも、公式リリースから取得し SHA-256 を確認できたときだけ判断してください。Smart App Control がブロックした場合はアプリ単体の例外を設定できません。Smart App Control、SmartScreen、Defender などのシステム保護を無効にせず、その端末では実行しないでください。

### チェックサムの確認

インストール前に成果物と同名の `.sha256` ファイルを使って SHA-256 を照合してください。Linux では `sha256sum -c Iris-linux-appdir.tar.gz.sha256`、macOS では `shasum -a 256 -c Iris-macos.zip.sha256` を使えます。Windows PowerShell では `Get-FileHash -Algorithm SHA256 .\Iris-windows.zip` の値を `Iris-windows.zip.sha256` の先頭のハッシュと照合してください。

## ビルドと実行

フォントやアイコンは実行ファイルに埋め込まれています。

```bash
cargo run -p iris-ui-shell
```

フォルダを引数に渡すと、そのフォルダを開いた新しいウィンドウで起動します（「新しいウィンドウで開く」もこの方法です）。

```bash
cargo run -p iris-ui-shell -- ~/Pictures
```

リリースビルドの実行ファイルは `target/release/Iris` に出力されます。

```bash
cargo build --release -p iris-ui-shell
```

FFmpeg や pdfium を使わない最小構成でもビルドできます。

```bash
cargo build --release -p iris-ui-shell --no-default-features --features minimal
```

| フィーチャー | 内容 |
|---|---|
| `video` | FFmpeg による動画サムネイル（標準で有効） |
| `pdf` | pdfium による PDF プレビュー（標準で有効） |
| `raw-full` | RAW の埋め込みプレビュー（ARW・CR2・CR3・DNG・NEF・NRW・ORF・RAF・RW2・X3F。標準で有効） |
| `raw-core` / `minimal` | RAW は ARW・CR3・DNG・NEF・NRW のみ。`minimal` は動画・PDF も無効 |

## 保存先

| 内容 | 場所 |
|---|---|
| 設定（`settings.json`・`layout.json`・`connections.json`） | OS の設定ディレクトリ（例: macOS は `~/Library/Application Support/iris`） |
| キャッシュ索引・転送ジョブ（SQLite） | OS のローカルデータディレクトリの `iris/` |
| ログ | OS のデータディレクトリの `iris/logs/` |
| ヘルプ（ステータスバーのヘルプボタンは全プラットフォーム共通、macOS の Help メニューは従来通り。選択した言語のガイドをテキストファイルとして書き出す） | OS のローカルデータディレクトリの `iris/help/` |
| パスワード・トークン | OS の資格情報ストア（キーチェーンなど） |

設定ファイルや DB の版が現在の版と違う場合、古いデータは読み込みません。
設定ファイルは `.corrupt-<時刻>` を付けて退避したうえで初期値で起動し（起動時に通知します）、
キャッシュ索引と中断中のジョブは作り直します。
設定とタブはウィンドウを閉じるときにも保存します。

pCloud はフォルダーの全項目を 1 回の応答で返します。`connections.json` の pCloud アカウントごとに
有限の `max_list_folder_json_bytes`（既定値 `16777216` バイト、16 MiB）を設定できます。
非常に大きなフォルダーが上限を超える場合は Iris を終了してから正のバイト数を増やしてください。
上限を大きくするとメモリ使用量も増える可能性があります。アップロード応答を含むその他の pCloud
JSON 応答の上限は 4 MiB のままです。旧形式で項目がない接続設定には 16 MiB を使います。

### バックエンドのサムネイルの上限

Iris を閉じて `settings.json` の最上位にある `direct_thumbnail` を編集します。省略した項目には次の既定値を使います。

```json
"direct_thumbnail": { "max_edge_px": 512, "max_alloc_bytes": 8388608 }
```

キャッシュにないバックエンドのサムネイル（JPEG・PNG・WebP）ごとに、`max_edge_px` は縮小前の幅・高さそれぞれの上限をピクセルで指定します。
`max_alloc_bytes` は `image` デコーダーの `max_alloc` に渡すバイト数（8 MiB）で、メモリ使用量全体の上限ではありません。
どちらも 0 以上の整数で、片方でも 0 ならバックエンドのサムネイルを使いません。デコード時に上限を超えた場合も原本から生成します。
要求するサムネイルの寸法、受信量の上限、原本のデコードには影響しません。

### PDF 本文検索の上限

アプリを閉じてから `settings.json` の `pdf_text_search` を編集できます。
未指定の項目は次の既定値になり、既存の設定ファイルもそのまま読み込めます。

```json
"pdf_text_search": {
  "input_bytes": 8388608,
  "decoded_bytes": 16777216,
  "text_bytes": 1048576
}
```

各 PDF について、実際に読み込む入力は 8 MiB、全ストリームの展開後データの合計は
16 MiB、空白を正規化した抽出本文は UTF-8 で 1 MiB までです。通常の本文検索を保ちつつ、
ファイルや圧縮データによるメモリ消費を制限する既定値です。ワーカー数は再帰検索ごとに
最大 4 並列で、複数の検索を同時に実行すると、その分だけ並列数が増えます。
入力バッファに加えて、展開データは一度に 1 ストリームだけ保持します。
文字列解析の作業領域やアロケータの容量も必要なため、これらはプロセス全体のメモリ上限ではありません。
値を増やす場合は並列数も考慮してください。`0` は無制限ではなく、その予算での処理停止です。

上限・読み取りエラー・未対応/壊れたストリームで処理が止まった PDF は検索候補から除外せず、
注釈に「PDF 本文の走査は不完全です」（英語では `PDF text scan incomplete`）を表示します。抽出済みの部分に一致があればその抜粋を表示し、
見つからない場合は一致の有無が不明であると表示します。入力と展開の予算をちょうど使い切った場合も、
追加の読み取りで上限を超えないよう保守的に不完全扱いにします。

本文検索は簡易ストリーム解析で、ページ選択やページ走査数は提供しません（API の
`pages_scanned` は常に `None`）。暗号化・複雑なフォント/文字マッピング・未対応のフィルタ等を
完全に解釈するものではなく、OCR も行いません。上限に達しなかった結果も本文の完全な抽出を保証しません。
これらの設定は PDF プレビューやサムネイル描画には影響しません。

## 開発

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

| 内容 | コマンド |
|---|---|
| fuzz（nightly と `cargo-fuzz` が必要） | `FUZZ_RUNS=1000 ./scripts/fuzz-all.sh` |
| SFTP / SMB の結合テスト（Docker が必要） | `./scripts/perf-transfer-containers.sh` |
| 依存クレートの脆弱性監査（`cargo-audit`） | `./scripts/audit-dependencies.sh` |
| パッケージ作成 | `./scripts/package-macos-app.sh`、`./scripts/package-linux-appdir.sh`、`./scripts/package-windows.ps1` |

GitHub Actions の構成は次のとおりです。

- `ci.yml`: push・プルリクエストのたびと週に 1 回、整形・lint・テスト・ビルドを実行します
- `release.yml`: `main` 上の version 一致 `v<version>` タグから、3 つの OS のアーカイブ・インストーラと SHA-256 チェックサムを検証して GitHub Release に添付します
- `fuzz-long.yml`: 週に 1 回、長時間の fuzz を実行します
