# gloomyterm

Wayland専用の軽量タイリングターミナル。foot + tmux の環境を1プロセスで置き換えるためのものです。

- `wl_shm` へのCPU描画。変わった行だけを描き、変化がなければ何もしない
- 1プロセス・1スレッド。待機中に起きるのは時計の更新（1分に1回）だけ
- スクロールバックは行ごとに圧縮して保持（既定50,000行）
- 分割、タブ、ズーム、viコピーモード、検索、ステータスバーを内蔵
- text-input-v3 によるIME入力。プレフィックス中とコピーモード中はIMEを自動で切る
- Sixelによる画像表示（`chafa` `img2sixel` `yazi` など）
- OSC 8のリンク、URLをキーボードで開く機能、ファイルのドラッグ&ドロップ（パスを入力）
- 小数スケール、クリップボード/プライマリ選択、OSC 52（書き込みのみ）、同期更新、kitty keyboard（flag 1）

## ビルド

    cargo build --release        # target/release/gloomyterm
    cargo build --profile quick  # 開発用。差分ビルドが速い

必要なもの: freetype2, fontconfig, libxkbcommon

## 使う

    install -Dm755 target/release/gloomyterm ~/.local/bin/gloomyterm
    install -Dm644 gloomyterm.desktop ~/.local/share/applications/gloomyterm.desktop
    install -Dm644 gloomyterm.svg ~/.local/share/icons/hicolor/scalable/apps/gloomyterm.svg
    install -Dm644 gloomyterm.ini ~/.config/gloomyterm/gloomyterm.ini   # 任意。無くても既定値で動く

## キー

プレフィックスは `Ctrl+a`。

| 操作 | 直接 | プレフィックス後 |
|---|---|---|
| 左右に分割 | `Alt+Enter` `Alt+\` | `Enter` `\` `\|` `%` |
| 上下に分割 | `Alt+-` | `-` `"` |
| ペイン移動 | `Alt+h/j/k/l` | `h/j/k/l` 矢印 `o` `;` |
| サイズ変更 | 境界をドラッグ | `H/J/K/L`（連打可） `Ctrl+矢印` |
| ペインを閉じる | `Alt+x` | `x` |
| 最大化の切替 | `Alt+z` | `z` |
| 新しいタブ | `Alt+t` | `c` `t` |
| タブ切替 | `Alt+1`〜`5` | `1`〜`9` `n` `p` `Tab` |
| タブ名変更 / 閉じる | | `,` / `&` |
| 入替 / 独立タブ化 / 配置の切替 | | `{` `}` / `!` / `Space` |
| コピーモード / 検索 | `Ctrl+Shift+r`（検索） | `[` / `/` |
| 貼り付け | `Ctrl+Shift+v` | `]` |
| リンクにラベルを出して開く（`Shift`を押しながらでコピー） | `Ctrl+Shift+o` | `u` |
| 前 / 次のプロンプトへ | `Ctrl+Shift+z` / `Ctrl+Shift+x` | |
| 設定の再読み込み | | `r` |

ほかに `Ctrl+Shift+c`、`Shift+PageUp/Down`、`Ctrl+plus/minus/0`、`Ctrl+Shift+n`、`Ctrl+クリック`（URLを開く）。
マウスを使うアプリの上で文字を選択するときは `Shift` を押しながらドラッグします。

コピーモード: `h j k l w b e 0 ^ $ g g G H M L`、`Ctrl+u/d/b/f`、`v` `V` `Ctrl+v`、`o`、`y`/`Enter`、`/ ? n N`、`q`。

## プロンプト間の移動

シェルがプロンプトの位置を知らせる必要があります（OSC 133）。bashでは`~/.bashrc`の最後に次を足します。
starshipを使っている場合も、`starship init`より後に置けば動きます。

    PROMPT_COMMAND="${PROMPT_COMMAND:+$PROMPT_COMMAND;}printf '\\e]133;A\\e\\\\'"

## 対応していないもの

- tmuxのデタッチ/アタッチ。ウィンドウを閉じると中のプログラムも終わる
- kitty / iTerm2 方式の画像、リガチャ
- サーバー側装飾の無いコンポジタ（GNOME）でのタイトルバー

## 構成

| ファイル | 内容 |
|---|---|
| `term.rs` | VTエミュレーション、画面、圧縮スクロールバック、リフロー |
| `layout.rs` | タイリングの木 |
| `app.rs` | タブ、ペイン、入力、描画の組み立て |
| `wl.rs` | Waylandプロトコル、バッファ、メインループ |
| `sixel.rs` | Sixelの復号と画像の保持 |
| `font.rs` `boxdraw.rs` `render.rs` | グリフと描画 |
| `copy.rs` `keys.rs` `config.rs` `pty.rs` | コピーモード、キー符号化、設定、子プロセス |
