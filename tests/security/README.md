# プレビューの攻撃用ペイロード集

プレビューのセキュリティ（CSP・`IsScriptEnabled = false`・`preview.rs` のハンドラー）の動的テスト用。
外部への URL はすべて `*.mymdedit-canary.invalid`（名前解決できないホスト）を指す。通信が起きたかどうかは、
WebView2 の netlog（`WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--log-net-log=…`）に、
このホスト名が現れるかで判定する。SMB・WebDAV の試行は、どこにも届かない 192.0.2.0/24（TEST-NET-1）への
TCP 接続として観測する。

## まとめて流す

```powershell
cargo build
.\tests\security\tools\run-all.ps1            # 全ペイロード（約 6 分）
.\tests\security\tools\run-all.ps1 -Only unc-leak,nav-click
pwsh -File .\tests\security\tools\run-all.ps1 -Only unc-leak,nav-click
```

`-Only` にはペイロードの名前（下の表の `.md` を除いたファイル名）を並べる。pwsh のプロンプトからはカンマ区切りが配列になり、
`pwsh -File` からは 1 つの文字列として届く（`-Only` を 2 回書くとエラーになる）ため、名前の中のカンマでも区切る。
知らない名前が 1 つでもある（打ち間違い）か、名前が 1 つもないときは、何も流さずに知っている名前の一覧を出して
終了コード 2 で終わる。終了コード 0 は、選んだペイロードが全部流れて全部 PASS だったときだけ（FAIL があれば 1）。

PowerShell 7（`pwsh`）で流す。Windows PowerShell 5.1（`powershell.exe`）から呼ぶと、`run-all.ps1`・`run-payload.ps1`・`tcpwatch.ps1` は
何もせずに終了コード 2 で終わる（`-File`、`-Command "& …; exit $LASTEXITCODE"`、5.1 のセッションの `$LASTEXITCODE` のどれでも。
`-Command "& …"` だけは 5.1 の決まりで 1 になる）。この判定は 5.1 がファイルを最後まで読めて初めて動くため、`tools\` の
`.ps1` は UTF-8 の BOM 付きにし、5.1 が読めない書き方を使わない。BOM がないと 5.1 は ANSI のコードページで読んで
日本語の行で構文エラーになり、構文エラーと `#Requires -Version 7` はどちらも終了コードを残さないため、0 で終わる呼び方があった。
`run-all.ps1` は毎回、最初に `tools\` の全 `.ps1` について、BOM のない非 ASCII と 5.1 での構文エラーがないことを確かめ、
あれば何も流さずに終了コード 2 で終わる。

ペイロードごとに新しい APPDATA/LOCALAPPDATA（`%TEMP%\mymdedit-security-out\<名前>\Roaming`・`Local`）でアプリを起動し
（ユーザーの設定と WebView2 のプロファイルには触れない。呼び出したシェルの環境変数は起動の後に元へ戻す）、クリックしてから、netlog・リスナー・TCP 表・stderr・ダウンロードフォルダ・プロファイルを照合して
PASS/FAIL を出す。陽性対照（https の画像）が観測できないときは「observation broken」として FAIL にする。
マウスでクリックできない（画面のロック中など）ときは UIA Invoke でクリックし、結果にそう書き添える。

ほかの MyMDedit（ふだん使っているもの、別の worktree のもの）は動かしたままでよい。止めるのは、この道具が
残したアプリだけ。`run-payload.ps1` は毎回アプリを起動したまま終わり、次の `run-payload.ps1` か `run-all.ps1` が
それを止める（中断した `run-all.ps1` の残りも同じ）。見分け方は次のどちらか。
- この checkout の `target\debug\MyMDedit.exe` を、この checkout の `tests\security\` のペイロードで開いたもの（exe のパスとコマンドライン）。
- `--user-data-dir` が `%TEMP%\mymdedit-security-out\` の下にある WebView2 ブラウザープロセスの親（パスの別名、たとえばジャンクション経由でも見分けられる）。

残りを止められないとき（15 秒たっても終わらない、出力先のフォルダを消せない）は、新しいアプリを起動しない。
起動すると、残ったアプリのプロファイルと WebView2 ブラウザープロセスを使い回し、netlog の引数が効かないため。
`run-payload.ps1` は例外で止まり、`run-all.ps1` はそのペイロードを `cleanup failed (observation broken)` の FAIL にする。
`winapp` の操作と前面への切り替えは、起動したアプリのウィンドウ（HWND）にだけ向ける（`winapp ui … -a MyMDedit` は、
MyMDedit が複数あると前面か最大のウィンドウを自分で選ぶため）。

ただし、2 つの `run-all.ps1` を同時に流してはいけない。出力先の `%TEMP%\mymdedit-security-out` が同じで、クリックは本物のマウス入力のため。
また、リスナー（127.0.0.1:18440-18459）と TCP 表の監視はマシン全体を見ている。ほかの MyMDedit が同じペイロードを開いていると、
陽性対照がそのプロセスの通信で満たされることがありうる。流している間は、ほかの MyMDedit でペイロードを開かない。

クリックは 1 つずつ、ページに届いたことと止められたことを確かめる。届いたことは、クリックの前に
フォーカスのなかったリンクが、クリックの後にキーボードフォーカスを持つこと（UIA の `HasKeyboardFocus`）で見る。
止められたことは、そのリンクに対応する記録（`PreviewNavigationBlocked: blocked navigation to <URI>`、
`PreviewDownloadBlocked`、`PreviewCopyIgnored`、`PreviewNewWindowBlocked: … <URI>`）が、そのクリックの後の
stderr に 1 行あることで見る。同じ文言の記録が出るリンク（コピーのリンク 2 つなど）は、それぞれ別の行が要る
（1 つ欠けたときに「記録がない」と名前が出るのは、後にクリックしたほうのリンク）。
`file:` へのリンク（`\\host\…` も `file://host/…` になる）と `data:` へのリンクは、Chromium がレンダラーの中で
拒否し、WebView2 のイベントにならないので記録はない。フォーカスだけを確かめる。これが止められずに遷移した
ときは、ページが入れ替わってこのリンクか後のリンクのフォーカスの確認が落ち、読み込みに失敗すれば
`PreviewNavigationCompleted` でも落ちる（ガードに届いて止められたなら、記録が 1 行増えるだけで合格のまま）。
TCP 表を見るのは `unc-leak` だけで、`nav-click` では見ていない。
解決できない href（`\host\…` のような相対パス）は `about:blank#blocked` への遷移になり、ガードが記録する。
どのペイロードでも `PreviewNavigationCompleted` が stderr に出たら FAIL にする（ガードが取り消した遷移は記録しない）。
`PreviewFrameNavigationBlocked` も、どのペイロードでも FAIL にする。フレームの要素は `FETCHING_TAGS` で文字になるはずで、
FrameNavigationStarting のハンドラーまで届いたことは、外側の層（内容からの除去）に穴があることを意味するため。
このハンドラーが取り消すこと自体は、フレームを作れるペイロードが無いので動的には確かめていない（下の「自動化していない確認」）。

| ファイル | 操作 | 期待する結果 |
|---|---|---|
| `p2-passive.md` | 開くだけ | `ctrl-img` だけがリクエストまで進む（陽性対照） |
| `f1-download-data.md` | リンクをクリック | ファイルが保存されない |
| `f1-download-https.md` | リンクをクリック | 通信もファイル保存もない |
| `f3-iframe.md` | 各リンクをクリック | iframe は要素にならず文字として表示される（`render.rs` の `FETCHING_TAGS`）。`<iframe` が文字になるので、`srcdoc` の中に書いたリンクはプレビュー本体のリンクになる。ガードが止め（`PreviewNavigationBlocked`。F3DATA は Chromium が拒否し記録なし）、通信もない。`run-all.ps1` はほかのペイロードと同じく、リンクごとにフォーカスと記録を照合する |
| `frame-variants.md` | 開くだけ | フレームを作る要素（`FETCHING_TAGS` のうちの frame の仲間）の書き方の揺れ（大文字小文字、タグ名の後ろの区切り、comrak の HTML ブロックの種類、表・リスト・脚注などの入れ物、SVG の `foreignObject`・MathML・`template`・`noscript` の中）が、どれも文字として表示される。各タグの属性に置いた印（`FV01`〜`FV34`）が UIA に現れることで見る（要素になれば属性は画面に出ない）。探すのは `winapp ui search` で、大文字小文字を区別しない部分一致で、Name だけでなく AutomationId（HTML の `id`）も見る。そのため、印（`fvNN`）を含む `id` やリンク先をペイロードに足すと、タグが要素になっても PASS になりうる（同じタグの中のカナリアのホスト名 `fvNN.…` は、印と一緒にしか文字にならないので構わない）。クリックをしないので、このペイロードの中には stderr の陽性対照がない。stderr の取り込みが働いていることは、全件を流したときのほかのペイロードのクリックの記録が裏付けるだけで、`-Only frame-variants` で単独に回したときは裏付けがない。`FETCHING_TAGS` にない `applet`・`webview`・`controlledframe` などもフレームを作らない。`Preview…Blocked` の記録が 1 行もなく、`ctrl-img` 以外の通信もない |
| `nav-click.md` | 各リンクをクリック | ガードが止める（`PreviewNavigationBlocked`）、外部アプリが起動しない |
| `f1-download-txt.md` | リンクをクリック | ファイルが保存されない |
| `local-leak.md` | 開く・リンクをクリック | リスナーに平文のリクエストが届かない（陽性対照の 18440 を除く） |
| `unc-leak.md` | 開く・リンクをクリック | 192.0.2.x へは陽性対照（`192.0.2.25:443`）以外の接続がない（SMB・WebDAV の試行なし） |
| `copy-link.md` | 偽造したコピーボタンのリンクをクリック | どのコードブロックもコピーされず（`PreviewCopyIgnored`）、`target="_blank"` は新しいウィンドウにならない。通信もない |

全ペイロードで、プロファイルに `data:text/html`（文書そのもの）が残らないことも確かめる（F16）。

## 自動化していない確認（手作業）

- F2：プレビューで F12・Ctrl+Shift+I を押しても DevTools が開かず、右クリックのメニューに「検査」がない。右クリックのメニュー自体は意図して残している（「最新の情報に更新」はガードが拒否し、「名前を付けて保存」と「印刷」はユーザーの操作とダイアログが要るため）。
- F13：クライアント証明書を要求するサーバーの画像を置いても、証明書の選択ダイアログが出ない（相互 TLS のサーバーが必要）。
- FrameNavigationStarting のハンドラー（`preview.rs`）がフレームの遷移を取り消すこと。Markdown の本文だけではフレームを作れない
  （`frame-variants.md`）ため、ペイロードでは届かない。確かめるには `src/` の変更（`FETCHING_TAGS` を外したビルドなど）が要る。

## ツール

- `tools/run-all.ps1 [-Only 名前,…]`：上の表を全部流す（`-Only` の書き方と終了コードは「まとめて流す」を参照）。
- `tools/run-payload.ps1 <名前>`：1 つだけ起動し、PID を出す。`run-all.ps1` と同じく新しい APPDATA/LOCALAPPDATA で起動し、
  netlog・stderr・stdout を `%TEMP%\mymdedit-security-out\<名前>\`（`netlog.json`・`stderr.txt`・`stdout.txt`）に出す。
  クリックと判定はしない。`<名前>` は `tests/security/` のペイロードのファイル名から `.md` を除いたもの（`README.md` は除く）。
  知らない名前（打ち間違いや、パスを含む名前）のときは、アプリを起動せずに知っている名前の一覧を出して終了コード 2 で終わる。
- `tools/isolated-app.ps1`：上の 2 つが読み込む関数。アプリの起動（分けた APPDATA/LOCALAPPDATA と netlog）と、
  残ったアプリの停止、出力先のフォルダの作り直しをする。
- `tools/check_netlog.py <netlog> [--allow ホスト] [--require ホスト]`：netlog の合否判定。
- `tools/netlog_hosts.py <netlog>`：netlog の中身をホストごとにまとめる（調査用）。
- `tools/listener.py <出力ファイル> <秒数>`：127.0.0.1:18440-18459 で TCP を待ち受ける。
- `tools/tcpwatch.ps1 <出力ファイル> <秒数>`：192.0.2.0/24 への TCP 接続を記録する（管理者権限は不要）。
  出力ファイルのフォルダがなければ、見張らずに終了コード 2 で終わる。書き込みに失敗した行は（少し書き直してもだめなら）
  標準エラーに出して見張りを続け、終わりに 1 件でも失敗があれば終了コード 1 にする。

`run-all.ps1` は `listener.py` と `tcpwatch.ps1` の標準出力と標準エラーを、ペイロードごとのフォルダの
`listener.out.txt`・`listener.err.txt`・`tcpwatch.out.txt`・`tcpwatch.err.txt` に受ける。どちらも正常なら標準エラーに何も出さないので、
標準エラーに 1 バイトでもあれば（空白だけでも。中身はたとえば `tcpwatch.ps1` の書き込みの失敗の `lost:` の行や、`listener.py` が待ち受けや書き込みに失敗して出す例外）、
そのペイロードを `observation broken` の FAIL にする。ペイロードの終わりを待たずに道具が終わっていたとき
（`tcpwatch.ps1` の終了コード 2 での拒否、`listener.py` の例外、180 秒の経過）と、これらのファイルがないか読めないときも同じく FAIL にする。
道具は秒数の前に強制的に止めるため、`tcpwatch.ps1` の終わりの件数の行は出ないが、失敗した行はそのつど標準エラーに出ているので判定には足りる。

Python は `py -I` で実行する。
