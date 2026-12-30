# 開発ガイド

## 準備

- Rust は `rust-toolchain.toml` の版（1.99.0）を使います。`rustup` があれば自動で入ります。
- 標準ビルドには FFmpeg の開発用ライブラリと `pkg-config` が必要です。
  - macOS: `brew install ffmpeg pkg-config`
  - Ubuntu: `sudo apt-get install pkg-config clang libavcodec-dev libavformat-dev libavutil-dev libavfilter-dev libavdevice-dev libswscale-dev libswresample-dev`
- macOS 以外で PDF のサムネイルを試すには pdfium の共有ライブラリを置きます（実行ファイルと同じフォルダ、インストール先の `lib/iris`、作業ディレクトリ、システムのライブラリパスの順に探します）。
- FFmpeg を入れずに開発するなら `--no-default-features --features minimal` でビルドします。

## ビルドと実行

```bash
cargo run -p iris-ui-shell
```

```bash
cargo run -p iris-ui-shell -- ~/Pictures
```

フィーチャーの一覧は [README](../README.md#ビルドと実行) にあります。

## テスト

```bash
cargo test --workspace
```

| 種類 | 場所 | 内容 |
|---|---|---|
| 単体テスト | 各クレートの `#[cfg(test)]` | 通常のテスト |
| 画面の結合テスト | `crates/ui-shell/tests/integration_smoke.rs` | 状態遷移と描画結果を JSON のスナップショット（`tests/snapshots/`）と比べる |
| RAW のゴールデンテスト | `crates/thumb-preview/tests/golden.rs` | 各 RAW 形式から埋め込みプレビューを正しく取り出せるか |
| SMB のフレーム | `crates/smb-client/tests/golden_frames.rs` | 固定のパケットを正しく解析できるか |
| ジョブ保存の負荷 | `crates/jobstore/tests/concurrent_500.rs` | 多数のジョブを同時に書き込んでも壊れないか |

画面を変えてスナップショットを更新するときは、`IRIS_SNAPSHOT_UPDATE=1` を付けてテストを実行し、差分を確認してからコミットします。

```bash
IRIS_SNAPSHOT_UPDATE=1 cargo test -p iris-ui-shell --test integration_smoke
```

### FFmpeg ピンの評価

現行の製品ピンは FFmpeg 8.1.4（libavcodec 62.28.104）です。FFmpeg 公式ダウンロードページでは 9.1（2026-11-20 公開）が最新 stable で、n9.1 の libavcodec は 63.24.100 です。ロック済み `ffmpeg-sys-next` 9.0.1 のビルドスクリプトは `ffmpeg_8_1`（62.28）と `ffmpeg_9_0`（63.1）の両方を認識します。このため 9.1 は現行ピンからの major ABI 移行であり、binding の crate version だけを理由に候補外にはできません。実際の各 OS ビルドと API 互換性を別途検証する必要があります。native compatibility evidence がないため、9.1 は現行ピンにはしません。

n8.1.4 の Changelog には、最終行・奇数幅の書き込み境界を含む libswscale、H.264/H.265 decoder / parser、MOV などの demux 処理の変更があります。Iris の動画サムネイルは libavformat で入力し、選択された video decoder を通して RGB24 に swscale 変換します（`crates/thumb-preview/src/video.rs`）。現行の生産ソースは、署名・SHA-256 検証、Linux/macOS/Windows の native build、ABI / dependency closure、および既定 feature の preview 検証を経て 8.1.4 に固定しています。`packaging/linux/ffmpeg.json` が共有 source pin で、各 platform の `ffmpeg-README.md` が runtime と証拠範囲を説明します。

FFmpeg の security ページは CVE の修正を主に major release ごとに掲載しています。n8.1.3 の Changelog には 8.1 ブランチへの CVE-2026-70628〜70632 の backport が記載されています。また n8.1.3 と n8.1.4 のソースミラーでは AV1 の primary-reference 境界チェックと RASC move 用 scratch buffer が確認でき、9.0 の CVE 一覧だけから 8.1.4 に未修正と判断することはできません。一方、Changelog はすべての変更の CVE・severity・対象入力や配布バイナリでの exploitability を示すものではなく、これらのソース確認も署名検証済み配布アーカイブのレビューに代わりません。壊れたメディアは引き続き untrusted です。

### PDFium 8193 候補の検証

未出荷の `chromium/8193` を比較するときは、正確な `mizu` 公開ヘッドに、内容が `8193` だけ（末尾改行なし）の通常ファイル `pdfium-8193-compatibility.request` を置いて `CI` を手動実行します。このマーカーがある場合だけ、Linux x64 と Windows x64 でツールチェーン準備、PDF プレビュースモークのビルド、比較を行います。比較後はマーカーを削除し、その後の公開ヘッドには残しません。出荷ピンと通常のプレビューは `chromium/8138` のままです。

比較は一時領域に候補 `8193` と出荷済み基準 `8138` の両ランタイムをステージし、同じ Iris PDF プレビュースモークで 2 つの合成 PDF を処理します。候補アーカイブは固定サイズ・SHA-256 と GitHub attestation を確認してから展開します。基準 `8138` は出荷用のピンと取得処理で検証し、この比較では再 attestation しません。白黒のコントラストとソフトマスクの合成を確かめ、各フィクスチャの寸法・RGB SHA-256 と `rgb_equal` の結果を JSON に記録します。RGB の一致は報告だけで、合格条件ではありません。アーカイブとネイティブファイルは保存せず、成果物の JSON は 4 KiB 以下です。

別の provenance probe は引き続きアーカイブを展開しません。GitHub API の候補 attestation には手動指定した PDFium ブランチと V8 の入力が含まれません。この比較が示すのは 2 つの合成 PDF に対する限定的な互換性だけであり、リリース準備の完了や広範な互換性を示しません。

### テスト用の共通部品

テストの補助は一か所にまとめています。新しいテストでは同じものを書かずにこれを使ってください。

| 場所 | 内容 |
|---|---|
| `thumb-preview` の `test_fixtures`（`test-fixtures` フィーチャー） | 合成した RAW（TIFF・BigTIFF・CR3・RW2・RAF・X3F）、JPEG、範囲読み込みを記録するメモリ上のストレージ |
| `smb-client` の `test_support`（`test-support` フィーチャー） | SMB の応答パケットと各コマンドの応答本体、16 進変換 |
| `ui-shell` の `test_support` | 一覧項目とオブジェクト参照 |
| `test-support`（`crates/test-support`） | ワークスペース全体で共有するサードパーティ依存の feature union |

ベンチマークや結合テストからは、`[dev-dependencies]` でフィーチャーを有効にして使います。

`test-support` はテストをビルドするメンバーの dev-dependency で、出荷するバイナリには入りません。cargo は同じクレートでも、コマンドが選んだパッケージによって有効な feature 集合が変われば別々にビルドするため、`cargo test -p A` と `cargo test -p B` の間で共有依存を作り直さずに済むよう、各メンバーが使う feature の和をここで一度に指定します。共有依存を足すときは、ここにも同じクレートと feature を足してください。抜けていても失敗はせず、共有が行われないだけです。一覧は各メンバーの解決結果（`cargo tree -p <member> -e features`）から作り直せます。

このクレートはコードを持たないため、依存は使われていないものとして `cargo machete` に報告されます。`crates/test-support/Cargo.toml` の `[package.metadata.cargo-machete]` の `ignored` に列挙してあるので、依存を足すときは `[dependencies]` と `ignored` の両方に足してください。

### SFTP / SMB の結合テスト

Docker で SFTP サーバーと Samba を立ち上げ、実際に転送します（数分かかります）。テスト用サーバーのホスト側ポートは `127.0.0.1` にのみ割り当てます。

```bash
./scripts/perf-transfer-containers.sh
```

SMB のプロトコル版や署名・暗号化の有無は環境変数（`IRIS_PERF_SMB_MIN_PROTOCOL` など）で切り替えます。CI では通常の SFTP 転送に加えて、OpenSSH のテストサーバーで DH group14 と 128 KiB ごとの再鍵を強制した 1 MiB 転送も行います。この短い互換性スモークは次のコマンドで再現できます。

```bash
IRIS_PERF_SKIP_SMB=1 IRIS_PERF_SFTP_SECURITY_SMOKE=1 IRIS_PERF_BYTES=1048576 \
  IRIS_PERF_SMALL_FILES=1 IRIS_PERF_SMALL_BYTES=1024 ./scripts/perf-transfer-containers.sh
```

Linux で `IRIS_PERF_SKIP_SMB=1 IRIS_PERF_APP_COPY=1` を設定すると、実際の転送処理で SSH 経由のコピー・移動、競合とキャンセルを確認します。コピー・移動時の競合・キャンセル・一時ファイルの消失と、ダウンロードや移動に成功した後の取り消しはマッピングを無効にしても同じ操作を行い、同じサイズと更新日時の別ファイルに置き換わった場合は取り消せないことも確認します。`/dev/shm` が作業ディレクトリと別のファイルシステムであることが必要です。NFS バックエンドを登録する前に、ローカルバックエンド間のアップロードとゴミ箱への取り消しを SSH の有無で比較します。サーバーと共有するのはバインドマウントであり、NFS の属性キャッシュなどは再現しません。

`IRIS_PERF_SFTP_BASELINE` に dev (`c4058727`) の信頼できる `sftp_perf_transfer` リリース実行ファイルの絶対パスを指定すると、同じコンテナで転送速度を比較します。各フィクスチャで mapped と dev の順を交互にした 4 組を測り、各方向の mapped/dev 比率の中央値を表示します。各転送時間には接続時間を含みます。入力フィクスチャと測定前のコピーの書き戻しはセットアップとして計測外です。raw `Upload` / `Download` 比率は従来どおり dev の通常転送時間だけを基準にし、同期や検証を加えません。

`MoveUpload` / `MoveDownload` は同じ最終状態と安全条件になる dev 側の作業を基準にします。dev `MoveUpload` はアップロード、リモート宛先の同期、全内容のダウンロード読み戻し、`diff -r` による検証、使い捨てのローカル元ファイル削除を含みます。dev `MoveDownload` はダウンロード、`diff -r` による検証、ローカル宛先の同期、リモート元ファイル削除を含みます。`dev_equal_work` の行には転送、同期、読み戻し／検証、元ファイル削除、合計の時間をミリ秒で表示します。dev の同じダウンロード測定を MoveUpload の読み戻しと MoveDownload の転送に使い、各移動比率の合計にはその転送時間をそれぞれ含めます。raw `Upload` / `Download` の比率はこの移動用の追加処理を含みません。

mapped MoveUpload は 8 MiB 超のファイルで、SFTP が確認した範囲を 8 MiB ごとに、同じステージを指す保持済みマウントハンドルから best-effort の書き戻しヒントで転送と並行して書き戻し始めます（Linux は範囲書き戻しの開始、それ以外は data sync）。これは書き戻しを早める機会であり、MoveUpload の必須の最終 SFTP sync やマウント同期を置き換えません。Linux の MoveDownload はアプリ同様に受信とディスク書き込みを重ね、前の書き戻し要求が処理中なら次の範囲をまとめ、受信終了時に末尾まで書き戻しを要求します。照合後の同期も必ず行います。Download / MoveDownload の `stage_stream_ms` は `stream_to_stage` 全体（ネットワーク受信、ステージ書き込み、Linux MoveDownload の書き戻しヒントを含む）です。アプリのゴミ箱処理や Undo 記録は含みません。

Linux の `IRIS_PERF_CIFS_STAGES=1` は両コンテナと `cifs-utils`、coreutils の `timeout`、非対話の `sudo` を使います。Samba と SSH で同じテスト用ディレクトリを公開し、暗号化した SMB 3.1.1 のマウントで一時ファイルを開きます。別経路での更新を見るためリースとキャッシュを無効にします。SSH 経由のコピーと移動で往復した内容とマウント上のコピーを元データと比較します。これは転送経路の確認で、アプリの競合処理や取り消しのテスト、速度比較とは別です。

Linux で `IRIS_PERF_CIFS_STAGES=1 IRIS_PERF_APP_COPY=1` を設定すると、同じ Samba/CIFS フィクスチャでアプリの転送処理だけを実行します。マウントした SMB 共有へのアップロードと共有からのダウンロードが SFTP 経路を選ぶこと、マッピングがない場合はマウント経路になること、ファイル単位の競合・キャンセル・移動の復旧と取り消しを確認し、速度測定は行いません。

手動のレポート専用比較では `IRIS_PERF_CIFS_STAGES=1 IRIS_PERF_APP_BENCHMARK=1` を使います。MoveUpload と MoveDownload をマッピング経由とマウント経由で同じ内容・同じ最終状態まで実行し、操作全体の中央値と操作後の追加読み戻し検証時間を別々に出力します。これは機能テストとは別で、速度の合否判定は行いません。

2026-12-30 の hosted Linux CI（run `52690776529`）では、64 MiB の同一ランダム payload を 3 組、経路順を交互にして測定しました。`apply_pending_item` 全体の中央値は MoveUpload が mounted SMB 506.55 ms / mapped SFTP 1278.82 ms、MoveDownload が mounted SMB 341.95 ms / mapped SFTP 761.03 ms でした。操作後に宛先全体を読む外部 byte 検証の中央値は、それぞれ 75.07 / 71.72 ms と 41.76 / 42.41 ms で、操作時間には含めません。各試行で経路、成功結果、元ファイル削除を確認し、宛先の全バイトを検証しました。この単一 runner と fixture の結果は一般的なネットワーク性能を示さず、速度の合否判定やユーザー向け速度主張には使いません。

SMB は 3.1.1（暗号化）、3.0（AES-CCM）、2.1（署名）の 3 通りです。

### fuzz

nightly と `cargo-fuzz` が必要です。対象は RAW・画像の判別・SMB のパケット・設定ファイル・マウント一覧・検索の解析です。

```bash
FUZZ_RUNS=1000 ./scripts/fuzz-all.sh
```

```bash
./scripts/fuzz-target.sh raw_tiff_parse
```

fuzz 用のクレートは各クレートの `fuzz/` にあり、ワークスペースとは別に依存を固定しています（`fuzz/Cargo.lock`）。

### ベンチマーク

`criterion` を使います。

```bash
cargo bench -p iris-thumb-preview
```

ほかに `backends`（ローカルの一覧）、`search`（10 万件の走査）、`transfer`（クライアント経由のコピー）、`ui-shell`（並べ替えと描画）にもあります。

## コードの決まり

CI で次のすべてを確かめます。手元でも同じコマンドで確認できます。

```bash
cargo fmt --all --check
```

```bash
cargo clippy --workspace --all-targets --no-deps -- -D warnings
```

```bash
cargo clippy --workspace --lib --no-deps -- -D warnings -D clippy::unwrap_used
```

```bash
cargo clippy -p iris-ui-shell --no-default-features --features minimal --all-targets --no-deps -- -D warnings
```

```bash
cargo machete
```

```bash
./scripts/audit-dependencies.sh
```

- 警告を `#[allow(...)]` で黙らせません。CI はこの属性を見つけると失敗します。
- ライブラリのコードでは `unwrap()` を使いません（テストは使えます）。
- `unsafe` は OS の API を呼ぶ一部のファイル（`scripts/check-unsafe-rust.py` の一覧）だけに置き、総数はその上限値を超えません。
- 使っていない依存クレートは残しません。
- ソースコードのコメントは英語で書きます。名前を言い直すだけのコメントは書かず、理由や制約など、読んでも分からないことだけを書きます。
- 古い形式のデータを読むための互換処理は書きません。形式を変えるときは版を上げ、古いデータは作り直します（[保存するデータ](architecture.md#保存するデータ)）。
- 同じ処理を二度書きません。既にある部品（ファイル種別の判定 `MediaFormat`、ストレージの既定動作、テスト用の共通部品など）を使います。
- コミットメッセージは英語の 1 行です。

### 日時依存の方針

日付トークンとカレンダー、EXIF の日時、タイムスタンプ整形には `chrono` 0.4.45 を使う。RUSTSEC-2026-0543 は未メンテナンス状態の通知であり、現時点で欠陥や CVE は報告されていない。`jiff` は 1.0.1 で、`jiff-chrono-conversions` 0.2.0（MIT）は `jiff-10` を既定で有効にし、`jiff` 1.x への変換を提供する（docs.rs の crate ドキュメントで確認）。ただしこの conversions crate は 2026-11-16 公開で、固定ツールチェーンとの MSRV/feature 互換性と、既存の日付フィルタを含む 11 箇所の呼び出しサイトの挙動等価性は未検証である。そのため依存グラフは変更しない。リリース後に、11 箇所の呼び出しサイトについて依存リゾルバの記録、オフラインビルド、ゴールデンテストによる挙動確認を行い、移行の可否を評価する。再検討する条件は、`chrono` に実害のある advisory が出たとき、または上記の評価が完了したときとする。

## 依存クレートの更新

Dependabot の PR は、リリース済み製品への外部更新提案として既定ブランチ `main` を対象にします。内容をレビューし、採用する変更は `dev` 上の開発作業として取り込みます。`main` へ直接マージせず、リリース時に `dev` から `main` へ昇格します。`.github/dependabot.yml` の既定ルーティングは維持します。

Dependabot が毎週、更新のプルリクエストを作ります。手元でまとめて最新にするときは次のようにします（`cargo-edit` が必要です）。

```bash
cargo upgrade --incompatible
```

```bash
cargo update
```

fuzz 用のクレートは各 `fuzz/` ディレクトリで同じ操作をします。

## リリース

リリースは `main` 上の `v<version>` タグから作ります。タグとルート `Cargo.toml` の workspace version が一致し、`main` の履歴に含まれることを workflow が検証します。タグを push する前に Windows の product runtime と各 OS のインストーラが利用可能で、対象の導入・起動確認が済んでいることを確認してください。workflow は作成済みタグから公開するため、事前確認の代わりにはなりません。

`release.yml` は macOS（ZIP と PKG）、Linux（AppDir archive と DEB）、Windows（ZIP と setup executable）の成果物を作り、それぞれの SHA-256 ファイルを検証します。macOS/Linux は stage の実 bytes から native-evidence sidecar を生成して audit・policy gate を実行し、Windows は同じ SHA の検証済み product stage を使います。タグ push と `workflow_dispatch` は同じ `verify-release` ジョブで paired-parity evidence、release policy、全成果物の inventory と checksums、および最終成果物の evidence を検証します。この読み取り専用ジョブが成功したタグ push だけが Release を公開します。

タグの push と `workflow_dispatch` はどちらも未署名の配布物のみを作成します。macOS アプリは発行元を示さない ad-hoc 署名のみで、PKG は未署名です。どちらも公証されません。Windows セットアップと ZIP 内の `Iris.exe` に Authenticode 署名はなく、Linux の配布物も未署名です。警告と確認手順は [リリースガイド](release-ja.md) を参照してください。

macOS の ZIP は成果物のアップロード前にパスと Mach-O 実行ファイルを検査します。`ditto` で一時ディレクトリへ展開し、その `Iris.app` を `codesign` で検証します。`audit-macos` に未署名であること・ZIP のサイズ・SHA-256 を含む JSON を保存し、公開前にダウンロード済みの ZIP と照合します。アップロード前の verifier はアプリを起動しません。CI では合成アプリを使い、資格情報を使わずに実 macOS の `ditto` と `codesign` でも同じ verifier を試します。

タグ前の `macos-runtime-validation` と Release workflow（`v<version>` タグの push と手動の `workflow_dispatch` の両方）は、最終 `Iris-macos.zip` と隣接する `.sha256` を使って起動を確認します。Release workflow は package job がアップロードした `release-macos` を別の macOS runner で取得し、チェックサムを再生成せず照合します。タグ実行では、この起動確認に失敗すると公開しません。安全性と署名を検証して一時領域に展開した `Iris.app` の実行ファイルを、隔離した `HOME`・`TMPDIR` と合成入力で直接起動します。WindowServer でその PID のオンスクリーンウィンドウを制限時間（既定 30 秒）内に約 1 秒間隔で連続して観測できた場合のみ成功とし、プロセスを終了して一時ファイルを削除します。`macos-app-zip-startup.json` は ZIP のサイズ・SHA-256、未署名であること、macOS のバージョンとビルド、起動結果を記録します。Release workflow は起動確認に成功すると、この JSON を `audit-macos-app-zip-startup` artifact に保存します。通常のダウンロードで付く quarantine や Gatekeeper の初回起動時の挙動は検証していません。

macOS package を作る job とは別の使い捨て runner が、最終 `Iris-macos.pkg` と checksum を取得・照合してから install / launch rehearsal を行います。`/Applications/Iris.app` や `dev.tk.iris` receipt が既に存在すれば中止し、クリーンな system target にだけインストールします。空の `HOME`・`TMPDIR` と合成入力で runner ユーザーとして起動し、Iris の PID が所有するウィンドウだけを確認して、そのテストインストールだけを削除します。ディスクイメージ、mount、keychain、個人データ、実資格情報、外部サービスは使いません。PKG の digest と macOS version、起動結果を JSON に残します。この検証は正確な PKG の install / startup を確認しますが、通常のブラウザーダウンロードからの Gatekeeper 初回起動を証明しません。

Windows の installer smoke は、配布する `Iris-windows-setup.exe` の SHA-256 を照合してから、使い捨て runner の一時ディレクトリにインストールします。インストール済みファイルの名前・サイズ・SHA-256 を `product-inventory.json` と照合し、Inno Setup の uninstaller files は別枠で記録します。それ以外の余分なファイルやディレクトリは失敗です。

照合済みの `Iris.exe` だけを合成フォルダに対して起動します。`HOME`・`USERPROFILE`・`APPDATA`・`LOCALAPPDATA`・`TEMP`・`TMP` は起動ごとに分離し、環境変数では変わらない Windows の既知のフォルダにも既存の Iris データがない runner を使います。Win32 API で起動した PID が所有する同じトップレベルウィンドウを観測し、45 秒以内に、画面上で最小化も非表示もされていない状態が 2 秒間続いた場合だけ成功です。失敗時も起動プロセスを終了し、合成フォルダと一時環境を削除して、一時インストールの `unins000.exe` を実行し、残留を検査・削除します。

`audit-windows` には payload 照合結果と、setup・inventory の SHA-256、Windows のバージョンとビルド、起動結果を含む `windows-installer-startup.json` を保存します。

Windows のポータブル ZIP は、setup を起動しない別の `windows-latest` runner で検証します。既存の Iris プロファイルや setup の既定のインストール先がある場合は中止します。`windows-release-assets` から取得した `Iris-windows.zip` の SHA-256 を package result と、各ファイルの名前・サイズ・SHA-256 を product inventory と照合しながら、新しい一時ディレクトリに展開します。展開した `Iris.exe` を installer smoke と同じ合成入力・隔離環境・ウィンドウ観測条件で起動します。`audit-windows-portable-startup` に ZIP の SHA-256、Windows のバージョンとビルド、起動結果を含む `windows-portable-startup.json` を保存します。この job が成功し、公開直前の `Iris-windows.zip` の SHA-256 が記録と一致した場合にのみ公開します。

Windows の起動確認では署名ポリシーや Windows の保護設定を変更しません。通常のダウンロード時の SmartScreen や Smart App Control の挙動は検証対象外です。

macOS と Linux で手元の `dist/` に製品版を作るには、`cargo-about` 0.9.3 をインストールし、先に `cargo fetch --locked` を実行してください。製品版のパッケージ作成では FFmpeg のビルド前に対象 OS の依存ライブラリのライセンス表記を生成します。

| OS | コマンド | できるもの |
|---|---|---|
| macOS | `./scripts/package-macos-app.sh` | pinned FFmpeg/liblzma を含む `Iris.app` と ZIP/PKG（[runtime/source/notice](../packaging/macos/ffmpeg-README.md) 同梱） |
| Linux | `./scripts/package-linux-appdir.sh` | `Iris.AppDir`（`appimagetool` があれば AppImage にできる） |
| Windows | `./scripts/package-windows.ps1` | 検証済み product stage から `Iris.exe` を含む ZIP と setup installer を作成。`IRIS_PRODUCT_STAGE` / `IRIS_PRODUCT_INVENTORY` / `IRIS_PRODUCT_ZIP` / `IRIS_RELEASE_OUTPUT_DIR` が必須 |

### 公開しないパッケージ監査

`Release` の **Run workflow** で監査機能を含む workflow revision を選択します。
監査対象はその `workflow_dispatch` run の `github.sha` に固定され、全 OS の package job が同じ SHA を checkout します。
独立した revision 指定欄はなく、実行後に監査対象を別の commit へ差し替えることはできません。
手動実行はタグを選んでも `publish` を実行しません。
手動実行とタグ push のどちらでも、Linux パッケージは読み取り専用の GitHub token を使って PDFium の upstream attestation を検証します。PDFium `chromium/8138` の `pdfium-attestation.json` を取得し、18,267 bytes と
SHA-256 `7526f4b934ab498d6206ac7f3d78dd4ce8e0f7d3175227ab3f4ecc255d950ad7` の一致を必須とします。
`gh attestation verify --bundle` は固定 archive の subject、upstream repository、signer workflow
`github.com/bblanchon/pdfium-binaries/.github/workflows/build-all.yml`、signer/source digest
`0eb94b28c2252d2baae3dfe15dc6b237131d8cd8`、source ref `refs/heads/master` を検証します。
失敗時は stage せず終了し、取得した bundle は一時 directory とともに削除します。
`main` 到達性とタグ・workspace version の一致はタグ push でのみ検証します。

実行の Actions artifacts に `release-macos` / `release-linux` / `release-windows` と、
別名の `audit-macos` / `audit-linux` / `audit-windows`（JSON）が残ります。
`verify-release` は `release-*` と各 OS の audit artifact、paired-parity evidence を取得して照合します。公開ジョブが取得するのは検証済みの `release-*` だけです。監査は検証失敗時にも可能な範囲で実行します。
監査追加はリリース公開やライセンス・脆弱性対応の承認ではありません。

- macOS: staged `Iris.app` の実行ファイル・dylib の SHA-256 と `otool` load commands、
  解決できた依存を記録します。製品の pinned FFmpeg の source/signature/configuration と
  署名後 dylib の hash・SDK closure・必須 preview corpus 結果はアプリ内の
  `Contents/Resources/ffmpeg/` と `ffmpeg-runtime.json` に同梱します。
  別の report-only 比較で採取する Homebrew metadata は製品 runtime の証明ではありません。
- Linux: staged Iris と PDFium から `readelf` / `ldd` で辿った依存の SHA-256、
  所有 Debian package の正確な installed/source version、APT origin 情報と copyright を記録します。
  APT 設定は過去のダウンロード元の証明ではありません。bundled PDFium の PROVENANCE、
  VERSION、args.gn、LICENSE と第三者ライセンスも記録します。
- FFmpeg 情報は辿った**実ライブラリ**を別プロセスで読み、その version/configuration/license API
  を問い合わせます。`ffmpeg-next` や別の `ffmpeg` 実行ファイルから推測しません。
  読込み失敗・不足証拠は失敗として残ります。
- Windows: リリース成果物の product variant、staged executable の SHA-256 と payload files、
  利用可能なら LLVM / Visual Studio ツールによる PE imports を記録します。
  FFmpeg/PDFium は検証済み exact-SHA product stage 由来で、動画・PDF preview はその stage の evidence に基づきます。

各 OS の report は `rustc --version --verbose` の host を使い、
`cargo tree -p iris-ui-shell --target <host> --offline --locked --prefix indent --charset ascii --format '{p}|{f}' -e normal,build`
を実行します（3 OS とも Cargo defaults の product graph です）。
product graph、有効 features、target filtering 後の normal/build edges はこの package-rooted tree が正とし、
`cargo metadata --format-version 1 --locked --offline --filter-platform <host> --manifest-path crates/ui-shell/Cargo.toml`
（同じ Cargo defaults）は package/license カタログにのみ使います。Cargo tree の build group から edge kind を読み、
metadata の未評価 target predicates は graph に載せません。
`cargo metadata` 単体は workspace 全体を解決するため per-node features が水増しされる
（dev/bench 由来の image/avif、tokio/test-util、iris-thumb-preview/test-fixtures 等）ので、
resolve の features は記録しません。`iris-ui-shell` を起点とする normal/build closure だけを記録し、
dev-only・未到達の workspace package・他 target の依存は含めません。package ID/source/version、
tree の有効 features は同じ package ID の全出現から union して保持します（runtime/build context ごとの feature set 自体は個別に出しません）。宣言された license/license-file（未指定は null と `missing_metadata`）、
依存 edges を保持します。`dependency_kind` は normal/build/ambiguous（同一 package edge が両方に出た場合）を区別し、
分類を `dependency_kinds` に残します。`proc_macro` は依存先の proc-macro target を表し、
package の `contexts` は runtime/build/proc-macro を区別します。build tool・proc-macro の
normal 依存も build-time として伝播します。同じ package が複数 context に現れることがあります。
これは Cargo tree/metadata の宣言情報であり、license 式の互換性判定、Iris の license の推定、
native code の網羅性の保証ではありません。path source は null（`source_kind=path`）です。

`python scripts/test-release-audit.py` と `python scripts/test-release-policy.py` は軽量・offline の回帰検証です。
レポートは `python scripts/release-audit.py <macos|linux|windows> --output <file>` でも生成できます。
既定値は `IRIS_RELEASE_AUDIT_MAX_REPORT_BYTES=2097152`、
`IRIS_RELEASE_AUDIT_MAX_COMMAND_BYTES=32768`、`IRIS_RELEASE_AUDIT_MAX_TEXT_FILE_BYTES=131072`、
`IRIS_RELEASE_AUDIT_MAX_METADATA_BYTES=8388608`、
`IRIS_RELEASE_AUDIT_MAX_CARGO_PACKAGES=1024`、`IRIS_RELEASE_AUDIT_MAX_NATIVE_FILES=256`、
`IRIS_RELEASE_AUDIT_MAX_NATIVE_COMPONENTS=4096`、
`IRIS_RELEASE_AUDIT_COMMAND_SECONDS=30` と policy JSON の byte limit
`IRIS_RELEASE_POLICY_MAX_BYTES=65536` です。すべて同名の GitHub repository variables
で調整でき、release の全 audit job に適用されます。個別実行では `--max-report-bytes`、`--max-command-bytes`、
`--max-text-file-bytes`、`--max-metadata-bytes`、`--max-cargo-packages`、`--max-native-files`、`--max-native-components`、`--command-seconds`、
`--max-policy-bytes` で上書きできます。すべて正の整数で、report budget は
JSON metadata を保持できる大きさが必要です。ライセンス文書などのテキストファイルは 1 ファイルごとに
128 KiB（既定値）まで取得し、通常のコマンド出力の上限 32 KiB（既定値）とは別に制限します。
抜粋には元ファイル全体の hash と `truncated`、容量不足には `omitted_records` が付き、どちらも release policy は拒否します。
cargo metadata/tree の stdout/stderr はそれぞれ metadata byte limit で制限し、超過時は producer を停止します。
cargo command 失敗・timeout・byte 超過・不正 JSON/tree 形式は graph `status=absent`、package 上限は `status=partial` と
`truncated=true` です。graph 全体が残り report budget に入らなければ、代わりに欠落理由を記録します
（その記録も入らない場合は `omitted_records`）。report 全体の 2 MiB 既定上限は変わりません。
環境変数一覧や credential は取得せず、runner の workspace/home/temp paths は JSON 出力内でも置換します。
GitHub Actions 外でも workspace root と home は `$WORKSPACE`/`$HOME` に置換し、絶対 path を残しません。
Iris 自体のライセンス、静的リンクされた全 native code、未解決・dlopen-only 依存、vendor の
patch 適用状況やライセンス互換性をこのレポートだけで保証するものではありません。

### Windows ネイティブプレビュー検証（非公開）

`CI` の手動 dispatch で `windows-ffmpeg-validation / validate` を呼ぶと、
`workflow_call` 専用の `Windows FFmpeg native validation` が `windows-2022` runner で
呼び出し元と同じ commit（exact SHA）だけを checkout して実行します。
署名検証済み FFmpeg 8.1.4 source と pinned vcpkg overlay から product をビルドし、
PE import closure、PDFium の固定 pin/`gh attestation verify` と staging、
インストール済み preview の video/PDF/RAW smoke を検査して JSON evidence に残します。
permission は read-only で、通常の dispatch では JSON evidence だけを upload します。
`export_release_assets: true` を指定した release workflow からの呼び出しでは、検証済みの
zip・インストーラー・package result・product inventory だけを gated に upload し、
release 側で SHA-256 と収録ファイルを再検証してから stage します。
同じ gated 経路で、PE import closure・validation inputs・product inventory から作った
reviewed な native evidence（JSON のみ、manifest と入力/asset の hash）を別 artifact として
export します。release 側は checksum sidecar を含む staged bytes と export 済み bytes を
照合して manifest を seal し、audit の `--native-evidence` に渡します。
manifest が欠落・不正な場合は `--require-native-evidence` が audit を失敗させます。
これは evidence の受け渡しであり、法的承認や release readiness の主張ではありません。

### Release policy gate（法的承認ではない）

`scripts/release-policy.json` は監査の収集機構とは別の保守的な公開ポリシーです。
タグ push 専用の `publish` job は同一 run の `audit-macos` / `audit-linux` / `audit-windows`
を個別に取得し、次の offline validator が成功してから Release を公開します。
package job がレポートを upload するだけでは公開を許可しません。

```sh
python3 scripts/test-release-policy.py
python3 scripts/release-policy.py audit/macos/macos.json audit/linux/linux.json audit/windows/windows.json
```

出力は必ず **policy check only**（legal/compliance approval ではない）です。
3 platform の schema、欠落・切り詰め、selected Cargo graph の完全性・edge/context の整合性を検査します。
Iris workspace の manifest と正規化 package ID が一致する path package は第三者の判定から除外し、
Iris の license を仮定しません。registry/git の runtime package（runtime+build を含む）は
宣言 SPDX 式を評価します。Cargo の旧 slash 表記は `legacy_cargo_license_aliases` に完全一致する
ものだけを、同じ二つの ID を同じ順序で結ぶ `OR` 式に正規化します。正規化後もすべての分岐と ID を
通常どおり評価します。`WITH`、括弧、`AND`、`OR` の順で結合し、`AND` は全項、`OR` は有効な選択肢の
少なくとも一つがポリシーを満たす必要があります。例えば `MIT OR GPL-3.0-only` は MIT を選べますが、
GPL 単独や `MIT AND GPL-3.0-only` は不可です。全分岐を構文検査するため、未知 ID・未対応 exception・
未登録の slash 表記・欠落 metadata は `OR` で隠せません。
build/proc-macro 専用 package の license は runtime 互換性の判定対象外です。

LGPL は、動的リンク/dlopen の native shared library に限り、external attestation なしで受理します。
必須なのは schema 2 の完全な native closure、source/notice/relinking の全 evidence、
hash と結び付いた既知の license 名、禁止 FFmpeg flags の不在です。外部の法的承認は要求されず、提供もされません。
`lgpl_legal_approvals` は既定で空で、Cargo の LGPL crate と static/embedded の native LGPL を
scope 付きで止めるために残しています（現行 gate が参照する `domain` は `cargo` / `native`）。
追加する場合は `lgpl_legal_approvals` に `subject`（完全 Cargo package ID または native component の
`<artifact-path>#sha256=<digest>#component=<id>`）、`license`（review 対象 ID）、`review`（法的 review の参照）を指定します。
これは明示的な legal-review approval とその参照を記録する欄であり、このツールが法的承認を与えるものではありません。
FFmpeg は exact library の hash と probe の path を結び付け、全 license/configuration pair を検査します。
さらに probe された library と出荷される全 `native-file` は closure の component に結び付いていなければならず、
probe された LGPL library は review license/disposition の component に結び付き、完全な source/notice/relinking
obligation が検証されます。component を落としたり、allowed license に付け替えたり、未掲載の native file を
追加した report は受理されません。
product の Cargo flags、必要な native component と許可 license 名は JSON で定義し、GPL/version3/nonfree flags、
未知・欠落の native evidence、動的リンクが明確でない LGPL（static/embedded）は公開を阻止します。
`ffmpeg-next` の license や別の `ffmpeg` executable では代用できません。
Linux PDFium は `provenance-check.attestation_verified == true` が必須です。
この値は staged `PROVENANCE.json` の archive pin、attestation bundle digest/size、signer/source identity、
subject と実際の staged library hash が一致する場合に限ります。audit は記録を検査するもので、
暗号学的検証は staging 時の `gh` が担当します。pin は fetch と audit で一致することを offline test で検査します。
staged `PROVENANCE.json` schema 2 は、tag-only 検証で実際に使った `gh` の X.Y.Z と実行ファイル SHA-256 も記録し、
report-only の場合は両値を `null` にします。audit はこの verifier identity を表示しますが、それだけで TUF trust root の内容や法的承認を証明しません。
TUF bootstrap の挙動は、記録された verifier binary に対応する upstream source で別途確認する必要があります。
Windows も build と graph の `product` variant が必須で、公開する zip・インストーラーは検証済み exact-SHA product stage 由来でなければなりません。
この gate は package 内容・build flags を変更しません。

#### Native closure evidence（audit schema 2）

collector は audit schema 2 を生成します。`--native-evidence <sidecar.json>` で別途作成・review した
構造化 evidence を渡すと、staged bytes を再 hash した inventory と照合して `native-closure` record に
格納します。sidecar と `--output` は `dist/<platform>` の外に置き、検査中に stage を変更しないでください。
macOS/Linux はリリース stage の後、`scripts/posix-native-evidence.py generate` が
`packaging/native-evidence/{macos,linux}-mapping.json` の review 済み rule と
`packaging/{linux,macos}` の pin を使って、`audit/native-evidence/{macos,linux}.json`（sidecar）と
review report を生成します。producer は stage 内の全 file を再 hash し、
`ldd` / `otool` で見つかった stage 外の native dependency も実 bytes に束ねます。
どの staged file にも一致する rule がなければ、また native file に review 済み license component が
なければ Sidecar を書かずに失敗します。FFmpeg は review disposition の LGPL component として
notice/source/relinking の義務を伴い、OS 提供ライブラリは review 済み mapping に載った
license bucket だけを使います（未掲載なら拒否）。macOS では FFmpeg の各 dylib の
Apple ld link map で、pin した liblzma.a の member が確認できたものだけに、
0BSD の allowed static component を追加します。公開シンボルからは推測しません。
`liblzma-build.json` に全 dylib の map hash、member 名（非含有は空配列）、LC_UUID、
install 後の hash を記録し、パスを含む map 自体は同梱しません。strip・署名後も UUID が
一致し、runtime report の `static_libraries` が全 dylib の署名済み bytes と manifest に一致し、
動的 liblzma dependency が無いことを検証します。pin/manifest の hash が一致しない場合、
report が欠ける場合、static component が 1 つも無い場合は sidecar を書きません。
sidecar は `dist/<platform>` の外に置き、
audit は `--native-evidence audit/native-evidence/<platform>.json --require-native-evidence` で
これを要求します。未知・改ざん・欠落は producer と audit の両方で fail closed です。
Windows は checked-in path を使わず、validation workflow が gated に export した
`windows-native-evidence`（JSON のみ）を release 側で staged/exported bytes に seal してから
`--native-evidence` に渡します。audit が `native-closure` record を作れない場合は失敗し、
`missing` のまま通過することはありません。
prepare は reviewed product inventory のすべての `.dll`/`.exe` を PE import closure と照合し、
review 済み license component のない native file は文件名を添えて拒否します。未知の binary に
license を推測することはありません。
旧 audit schema 1、sidecar の欠落、`complete: true` のような宣言だけでは closure 要件を満たしません。
この入力は package・runtime composition を変更せず、既存の公開 policy gate を迂回しません。

sidecar の schema は独立した整数 `1` で、top-level は `schema`, `artifacts`, `components` のみです。
未知 field/schema、重複 JSON key、重複 identity、欠落、曖昧な値は拒否します。
manifest の reference は `{path}` で指定できます。staged/native artifact と supporting staged evidence の
path は `dist/<platform>` からの exact relative path（`/` 区切り、例: `Iris.AppDir/usr/bin/Iris`）です。
`..`、`.`、重複 `/`、backslash、drive prefix は不可で、basename/glob による検索はしません。
stage 外の native dependency は収集済み `native-file` の exact 正規化 path を指定します。
supporting evidence は staged file のほか、collector が既に hash/size を記録した `file` の exact path も参照できます
（例: `/usr/share/doc/libgcc-s1/copyright`）。manifest の path を使って任意の filesystem file を読むことはありません。
collector は実 bytes の SHA-256 と size を inventory に保存し、各 reference を正規化済み絶対 path と
SHA-256 に展開して report に保持します。事前に build artifact の hash を知る必要はありません。
`{path, sha256}`（lowercase SHA-256）で pin することもでき、その場合は実 digest との一致が必須です。
policy validator は path-only 入力を受理せず、report 内の hash と size の整合性を引き続き検査します。
外部 URL や license filename だけを supporting evidence として渡すことはできません。

- collector の `staged-file` は `dist/<platform>` の全 file（最終 archive/installer と supporting docs を含む）、
  `native-file` は既存 native scan が読んだ実行 file/library です。native file は通常の `file` hash とも一致が必要です。
  `artifacts` はこの和集合を過不足なく一度ずつ列挙し、各項目は `file` reference と `coverage` を持ちます。
- `coverage` は `static`, `embedded`, `dynamic`, `dlopen` の全四区分です。各区分は
  `{components: [component-id, ...], evidence: [reference, ...]}`。
  link map、embedded/vendor inventory、loader/import inventory、dlopen/plugin manifest 等を stage に保存し、
  その digest を指定します。空の component list にも「該当依存なし」を裏付ける evidence が必要です。
  archive や docs のような非 native artifact も明示的に分類し、空 list の根拠を残します。
- `components` の各 record は `id`, `artifact`, `mode`, `name`, `source`, `modifications`, `license`,
  `obligations` のみです。id は report 内で一意、`artifact` は exact artifact reference、`mode` は上記四区分の一つ。
  coverage と component record は双方向に一致させます。同一 artifact/mode/name の重複も不可です。
  dynamic と dlopen-only の依存を静的 code の記録や Cargo graph で代用できません。
- `source` は `{origin, revision, evidence}`。正確な source の由来・revision と、それを裏付ける inventoried evidence を指定します。
  `modifications` は `{status, evidence}`。status は `unmodified` または `modified` のみで、
  前者にも source 比較の根拠、後者には vendor patch set/変更内容の evidence が必要です。unknown は不可です。
- `license` は `{id, disposition, evidence}`。id は policy の単一 license ID、または
  `native_license_exceptions` に完全一致する `WITH` 式です。一般の SPDX 複合式は受理しません。
  disposition は `allowed` または `review` で、対応する policy list または native 専用例外の scope と一致が必要です。
  唯一の例外は Linux の OS 提供 `libgcc_s.so.1`、`GPL-3.0-or-later WITH GCC-exception-3.1`、
  disposition `allowed` です。component name と artifact の basename が完全一致し、mode は dynamic/dlopen、
  `artifact_scope: external`（exact `native-file` hash と一致し、`staged-file` には存在しない）が必須です。
  collector の `dpkg-query -S` がその exact path（`/usr` merge の別表記を含む）の owner を確認した
  Linux `system-dependency` record も必要です。record の path/hash と `system_package: libgcc-s1` が一致し、
  raw `owner` も同じ package（任意の `:architecture` 付き）であることを照合します。package identity は architecture suffix
  のみを除いた完全一致で、filename から owner を推測しません。Iris はこの runtime を同梱しません。
  staged/bundled copy はこの例外の対象外です。GCC Runtime Library Exception の適用根拠、distro package の
  source/revision・変更状況、license と各 obligation の根拠は引き続き hash-bound inventoried evidence で必要です。
  例外は evidence の真実性・法的十分性の承認ではありません。
  GPL 単独、別の exception、他 component/platform/mode、Cargo license にはこの許可は適用しません。
  それ以外の GPL/AGPL・nonfree・未知 license は通りません。LGPL は dynamic/dlopen の native component なら
  artifact digest と component id に結び付いた source/notice/relinking evidence と完全な closure で受理され、
  外部 review は不要です。static/embedded の native LGPL と Cargo LGPL は scope 付き `native` / `cargo` review が
  必要で、相互に代用できません。FFmpeg の exact-library/probe 検査も別途必要です。
- `obligations` は `notice`, `source`, `relinking` の全三項目で、それぞれ `{status, evidence}`。
  status は `provided` または `not-applicable` のみ。非該当にも review 済みの根拠文書が必要です。
  `native_required_obligations` の既定 policy は allowed に notice、review に notice/source/relinking の
  `provided` を要求します。OS runtime 例外だけは scoped `required_obligations: []` で上書きします。
  Iris が library を配布・変更せず OS package が別途提供するため、Iris の配布物としての notice/source/relinking は
  `not-applicable` と記録できます。それでも三項目すべての明示的な status と、外部 OS 提供・非同梱を説明する
  review 済みの根拠文書の参照は必須です。他 component の義務は緩和しません。
  `provided` の source archive、notice、relink 用 object/instructions 等の実際の提供物は stage して参照します。
  すべての evidence list は非空で、重複なく、非空の `staged-file` または収集済み `file` の exact digest に結び付きます。

sidecar の読込は report byte limit、component 数は `--max-native-components` で制限します。
`--max-native-files` は既存 native scan に加え stage の走査 entry 数（directory を含む）と
artifact 和集合の数も制限します。stage 内への file symlink は hash 検査できますが、directory symlink、
stage 外への symlink、特殊 file は未対応として blocked です。超過・読込失敗・切り詰め・omission も通りません。
この共通 schema 検証は collector と validator で共有され、collector は入力側の自己申告 hash を inventory として採用しません。
validator は report 内の exact inventory digest と evidence reference を照合します。report は staged bytes を読んだ
信頼できる collector から取得する必要があり、この gate は署名・証明書や任意の report の真実性を検証する仕組みではありません。

**PASS は構造・digest binding と設定した policy の検査成功だけで、法的承認ではありません。**
文書の内容が完全・真正であること、source/notice/relinking が法的に十分であること、
upstream の権限、Iris 自体の license、配布全体の互換性を推定しません。
実際の evidence の収集・内容 review と必要な法的判断は別途必要です。
synthetic positive regression は到達可能な PASS を確認するだけで、production の license evidence や approval ではありません。


### Paired preview parity 計測（release readiness の主張ではない）

`scripts/parity_source_compare.py` は baseline/candidate を (B/C, C/B)×8 の順に 16 round 交互に測定し、各 round で corpus と J2K の入力・出力を再検証します。片側 15 サンプル × 16 round = 240 サンプルを時刻順に残し、各 timing に 16 個の block median（各 round の 15 サンプルの median）、round 差 (`round_deltas_ns`)、隣り合う逆順ペアの和 8 件 (`balanced_delta_sums_ns = [d0+d1, d2+d3, d4+d5, d6+d7, d8+d9, d10+d11, d12+d13, d14+d15]`) を記録します。pooled median 差は監査用で、gate には使いません。`scripts/release-parity.py` は block median と和を再計算し、8 個の order-balanced 推定値（各和/2）の両側 equivalence interval を設定された 2% margin（`min_relative_effect` × baseline median）と比較します。directional lower bound が margin を上回る demonstrated slowdown のみが gate を reject します。upper bound が margin を上回り lower bound が margin 以下の場合（高分散による幅広 bound や round 不足を含む）は inconclusive timing として報告し、parity として主張せず、exit code 0 で受け入れます。逆順化が相殺するのは、逆順の 2 round 間で共通ドリフトの増分がほぼ等しい場合だけです（計測間隔が対称なら局所線形ドリフトがこれに当たります）。任意の単調ドリフトや曲線ドリフトは除去できず、曲率が 2% margin を超える系統残差を生み、candidate 効果を割り当てていなくても gate が equivalence 非成立と判定する場合があります。margin は policy threshold であり、runner noise や false-positive rate を測った境界ではありません。inconclusive は equivalence が示されなかったことであり、candidate が slowdown を引き起こした証明ではなく、実 runner 上の判定信頼性は paired controls なしでは不明です。release gate は既定の preview coverage（photo、full RAW、video、HEVC、PDF の 5 operation と `required_features` の video、pdf、raw_full）を要求し、J2K を含む全 section で correctness 成功と timing 出力の一致を再検証し、単一 workflow run の 3 platform 報告と一致した source、build 設定、FFmpeg/PDFium の実 runtime を要求します。`status`、`verdict`、`result` が `passed` 以外の場合や `unknown`、`unavailable` の runtime 表示がある報告は parity 不明として release を block します。一般 CI の green や report-only diagnostic は acceptance になりません。この same-source preview diagnostic は release readiness や絶対性能を保証しません。

#### 反復 A/A 計測の結論

同一 binary・同一 runner で A/A を 3 回測った 2026-12-16 の run（b0dd413）では、各 report の
equivalence upper bound はすべて 2% margin 内でしたが、report 間の effect は
`image_generic::extract_image_thumbnail` で -0.19 / -0.30 / -6.59 ms、
`raw::extract_raw_thumbnail` で -0.10 / -0.21 / -0.89 ms と変動し、これら 2 operation の
report 内 sd は 0.11–0.45 ms でした。単一 report の sd は run 間の揺らぎを見積もらないため、
gate に反復測定は加えません。margin は設定された equivalence 閾値のままで、rejection は
equivalence 非成立として再実行してから regression と読みます。反復 diagnostic は目的を
果たしたため削除し、証拠は同じ run の `aa-parity-linux-repeated` artifact に残っています。

## CI

| ワークフロー | いつ | 内容 |
|---|---|---|
| `ci.yml` | push・プルリクエスト・週 1 回 | 整形、lint、テスト、依存の監査、ビルド、バイナリサイズの上限、SFTP / SMB の結合テスト、fuzz の短時間実行。CI の Windows ビルドは minimal 構成だが、リリースは検証済み product stage を使用 |
| `release.yml` | `main` 上の version 一致 `v<version>` タグ / 選択した run ref での手動監査 | 3 OS のパッケージ・チェックサムと別 artifact の監査レポート。Windows は検証用 reusable workflow の成果物を検証して stage し、インストール済みペイロードを product inventory と照合。Release 公開はタグ push のみ |
| `fuzz-long.yml` | 週 1 回 | fuzz を長時間実行 |

`ci.yml` の `workflow-contracts` は、checksum を検証した固定版 actionlint 1.7.12 で `.github/workflows/` を検査します。指摘は JSON Lines にして `.github/actionlint-baseline.jsonl` と並べ替えて比較し、追加・解消のどちらも差分として失敗します。
