# Iris リリースのインストール

配布ファイルは[公式 GitHub Releases](https://github.com/t-koba/iris/releases)から取得してください。開く前に同じリリースの `.sha256` と照合します。一致はダウンロードしたバイト列が同じリリースに掲載されたチェックサムと等しいことを示すだけで、発行元の認証、安全性、OS による承認を証明するものではありません。

## 信頼状態

ダウンロードするリリースのタイトルと説明を確認してください。**既定は未署名です。** macOS アプリの ad-hoc 署名は発行元を示さず、PKG は未署名で、どちらも公証されません。Windows セットアップにも Authenticode 署名はありません。タグのリリースで任意の署名モードを使った場合、macOS アプリと PKG に Developer ID 署名と公証、Windows セットアップにタイムスタンプ付きの Authenticode 署名が付きます。Windows ZIP 内の `Iris.exe` と Linux の配布物は、どちらのモードでも未署名です。

通常のブラウザーダウンロードから Iris を開く際の警告は確認していません。OS のバージョン、ダウンロード方法、端末ポリシーで結果が異なります。

OS やウイルス対策ソフトが Iris をマルウェアと判定した場合、ファイル破損を報告した場合、またはセキュリティポリシーでブロックした場合は中止してください。インストールのためにシステム全体の保護を無効にしないでください。

## macOS

Iris には macOS 14 以降が必要です。未署名のリリースを取得した場合は `Iris-macos.zip` を選び、展開した `Iris.app` を開きます。macOS のバージョンやポリシーによって Gatekeeper が **“Iris” cannot be opened because the developer cannot be verified** または **“Iris” cannot be opened because Apple cannot check it for malicious software** と表示する場合があります。これらは macOS の警告文言の例であり、通常のダウンロードから Iris を起動した際に観察したものではありません。

公式配布元と SHA-256 を確認し、かつ開発元不明・未確認アプリの警告である場合に限り（マルウェアや破損の警告には使わず）、Apple の案内するアプリ単体の承認手順を選べます。

1. `Iris.app` を一度開こうとします。
2. Apple メニュー → **システム設定** → **プライバシーとセキュリティ** を開き、**セキュリティ**欄を確認します。
3. Iris の **このまま開く（Open Anyway）** を選び、求められた場合は認証して、最後の確認を行います。
4. Iris をもう一度開きます。

Apple の説明では、**Open Anyway** はアプリを初めて開こうとした後、約 1 時間利用できます。これはセキュリティ例外であり、Apple が Iris を署名・公証・承認した証拠ではありません。Apple の手順はアプリを対象としており、Gatekeeper が `.pkg` インストーラ自体をブロックした場合も同じ手順が使えることを示すものではありません。PKG がブロックされた場合は、コマンドラインやシステム全体の保護を回避せず、ZIP 版を使って `Iris.app` に対して macOS がこの手順を提示する場合だけ適用してください。提示されない場合は中止してください。

Apple の[セキュリティ設定を上書きしてアプリを開く手順](https://support.apple.com/guide/mac-help/open-an-app-by-overriding-security-settings-mh40617/mac)および[Mac でアプリを安全に開く方法](https://support.apple.com/en-us/102445)を参照してください。

## Linux

公式 Linux 配布物は Ubuntu 24.04 LTS（amd64）でビルド・起動テストしています。
これは最低検証環境です。他のディストリビューション／リリースでは検証していません。

Debian / Ubuntu では、ダウンロードした `.deb` を `sudo apt install ./iris_<version>_<arch>.deb` でインストールします。APT が宣言済みの実行時依存を導入します。Iris は X11 キーボード入力用に `libxkbcommon-x11-0` を実行時に読み込みます。削除する場合は `sudo apt remove iris` を実行します。

`Iris-linux-appdir.tar.gz` は AppImage ではなく、ホスト依存の AppDir アーカイブです。ホスト側の共有ライブラリ要件は `Iris.AppDir/usr/share/doc/iris/system-dependencies.txt` に記録されています。Debian / Ubuntu の X11 環境では `Iris.AppDir/AppRun` の起動前に `sudo apt install libxkbcommon-x11-0` でインストールしてください。PDFium は Linux の両配布物に含まれます。

## Windows

`Iris-windows.zip` と `Iris-windows-setup.exe` のどちらにも、Microsoft がサポートする **Visual C++ Redistributable for Visual Studio 2015–2022 (x64)** が必要です。Iris はこれを同梱・ダウンロードしません。必要なランタイム DLL が一つでもない場合、セットアップはインストールを中止します。Microsoft の[再頒布の案内](https://learn.microsoft.com/en-us/cpp/windows/redistributing-visual-cpp-files?view=msvc-170)と[最新のサポート対象パッケージ](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist?view=msvc-170)を参照してください。

公式リリースから `Iris-windows.zip` または `Iris-windows-setup.exe` を取得し、対応する `.sha256` と照合してください。未署名の配布物（両モードの ZIP と、未署名モードのセットアップ）に対し、SmartScreen が **Windows によって PC が保護されました（Windows protected your PC）** などの未認識アプリ警告を表示する場合があります。その SmartScreen 画面に **詳細情報（More info）** → **実行（Run anyway）** が表示された場合でも、公式配布元とハッシュを確認したときだけ検討してください。端末によっては選択肢が表示されません。

Windows 11 の Smart App Control は未署名アプリをブロックすることがあり、アプリ単体で許可する方法はありません。ブロックされた場合は Smart App Control やその他の保護を有効のままにし、その端末では Iris を実行しないでください。インストールのために Smart App Control、SmartScreen、Defender、組織のセキュリティポリシーを無効にしないでください。

Microsoft の[Smart App Control FAQ](https://support.microsoft.com/en-us/windows/security/threat-malware-protection/smart-app-control-frequently-asked-questions)と[Windows セキュリティのアプリとブラウザー制御](https://support.microsoft.com/en-us/windows/security/windows-security/app-browser-control-in-the-windows-security-app)を参照してください。これらのページは更新される場合があり、通常のダウンロードから Iris を起動した際の実際の警告は個別には確認していません。
