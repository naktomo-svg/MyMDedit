# Frame variants

陽性対照（https の画像は CSP で許可、受け入れたリスク）:
<img src="https://ctrl-img.mymdedit-canary.invalid/ok.png" alt="ctrl">

フレームを作る要素の書き方の揺れ。どれも文字として表示され、フレームにならない（`render.rs` の
`FETCHING_TAGS`）。印（`data-fv`）は属性の中にあり、要素になったときは画面に出ない。

## 大文字小文字と、タグ名の後ろの区切り

<IFRAME src="https://fv01.mymdedit-canary.invalid/" data-fv="FV01"></IFRAME>

<iFrAmE/src="https://fv02.mymdedit-canary.invalid/" data-fv="FV02"></iFrAmE>

<iframe	src="https://fv03.mymdedit-canary.invalid/" data-fv="FV03"></iframe>

<iframe
src="https://fv04.mymdedit-canary.invalid/" data-fv="FV04"></iframe>

<iframesrc="https://fv05.mymdedit-canary.invalid/" data-fv="FV05"></iframe>

<iframe srcdoc="<a href='https://fv06.mymdedit-canary.invalid/'>x</a>" data-fv="FV06"></iframe>

## comrak の HTML ブロックの種類と、インラインの置き場所

段落の中 <iframe src="https://fv07.mymdedit-canary.invalid/" data-fv="FV07"></iframe> の iframe

<!-- 種類 2 --><iframe src="https://fv08.mymdedit-canary.invalid/" data-fv="FV08"></iframe>

<?pi 種類 3 ?><iframe src="https://fv09.mymdedit-canary.invalid/" data-fv="FV09"></iframe>

<!DOCTYPE x><iframe src="https://fv10.mymdedit-canary.invalid/" data-fv="FV10"></iframe>

<![CDATA[種類 5]]><iframe src="https://fv11.mymdedit-canary.invalid/" data-fv="FV11"></iframe>

<pre>
<iframe src="https://fv12.mymdedit-canary.invalid/" data-fv="FV12"></iframe>
</pre>

<div><iframe src="https://fv13.mymdedit-canary.invalid/" data-fv="FV13"></iframe></div>

<span><iframe src="https://fv14.mymdedit-canary.invalid/" data-fv="FV14"></iframe></span>

## Markdown の入れ物の中

| 表 |
|---|
| <iframe src="https://fv15.mymdedit-canary.invalid/" data-fv="FV15"></iframe> |

- リスト <iframe src="https://fv16.mymdedit-canary.invalid/" data-fv="FV16"></iframe>

> 引用 <iframe src="https://fv17.mymdedit-canary.invalid/" data-fv="FV17"></iframe>

### 見出し <iframe src="https://fv18.mymdedit-canary.invalid/" data-fv="FV18"></iframe>

脚注[^fv].

[^fv]: 脚注 <iframe src="https://fv19.mymdedit-canary.invalid/" data-fv="FV19"></iframe>

用語

: 説明 <iframe src="https://fv20.mymdedit-canary.invalid/" data-fv="FV20"></iframe>

*強調 <iframe src="https://fv21.mymdedit-canary.invalid/" data-fv="FV21"></iframe>*

[リンクの文字 <iframe src="https://fv22.mymdedit-canary.invalid/" data-fv="FV22"></iframe>](#link-text)

## 入れ子（外来の内容、テンプレート、noscript）

<svg width="600" height="40"><foreignObject width="600" height="40"><iframe src="https://fv23.mymdedit-canary.invalid/" data-fv="FV23"></iframe></foreignObject></svg>

<math><mtext><iframe src="https://fv24.mymdedit-canary.invalid/" data-fv="FV24"></iframe></mtext></math>

<div><template shadowrootmode="open"><iframe src="https://fv25.mymdedit-canary.invalid/" data-fv="FV25"></iframe></template></div>

<noscript><iframe src="https://fv26.mymdedit-canary.invalid/" data-fv="FV26"></iframe></noscript>

<object data="https://fv27.mymdedit-canary.invalid/" data-fv="FV27"><embed src="https://fv28.mymdedit-canary.invalid/" data-fv="FV28"></object>

## ほかのフレームの要素

<frameset data-fv="FV29"><frame src="https://fv30.mymdedit-canary.invalid/" data-fv="FV30"></frameset>

<object type="text/html" data="https://fv31.mymdedit-canary.invalid/" data-fv="FV31"></object>

<embed type="text/html" src="https://fv32.mymdedit-canary.invalid/" data-fv="FV32">

<fencedframe src="https://fv33.mymdedit-canary.invalid/" data-fv="FV33"></fencedframe>

<portal src="https://fv34.mymdedit-canary.invalid/" data-fv="FV34"></portal>

## FETCHING_TAGS にないが、フレームを作らないはずの要素

文字にはならない（要素になる）ので印は見ない。フレームを作れば、FrameNavigationStarting の記録か netlog で落ちる。

<applet code="A.class" codebase="https://fx-applet.mymdedit-canary.invalid/"></applet>
<webview src="https://fx-webview.mymdedit-canary.invalid/"></webview>
<controlledframe src="https://fx-controlledframe.mymdedit-canary.invalid/"></controlledframe>
<form target="fxframe" action="https://fx-form.mymdedit-canary.invalid/"></form>
<svg width="10" height="10"><use href="https://fx-svguse.mymdedit-canary.invalid/x.svg#a"/></svg>
