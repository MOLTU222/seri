# seri 1.0 基準実装（開発版 1.0.0.dev3）

書き出した音声を含むフォルダを、Gitと同じ操作で版管理するツールの基準実装です。
仕様は「seri v1.0 仕様書」を参照してください。この実装は仕様書の付録Bと検証用データの元になるもので、
速さより読みやすさと正しさを優先しています。

## 必要なもの

- Python 3.10以上、`numpy` `scipy` `soundfile` `zstandard`
- Cコンパイラ（`cc`）。初回実行時に `seri/arx.c` を自動でビルドします

```
pip install numpy scipy soundfile zstandard
```

ffmpeg は不要です（テストで音声を作るときだけ使います）。

## 使い方（Gitと同じ）

`bin/seri` がコマンド本体です（`bin` をPATHに入れるか、`python3 bin/seri ...` で実行）。

```
seri init
seri add .
seri commit -m "録音そのまま" -s Recorder
seri status
seri log --oneline
seri show                       # 音声は「何がどこで変わったか」を文章で表示
seri diff v1 HEAD
seri restore --source v1 mix.wav
seri switch -c bright           # 別案の枝
seri merge warm bright          # 衝突したら mix~warm.wav などで聞き比べ
seri checkout --theirs=bright mix.wav
seri tag v1.0 -m "公開版"
seri reflog
seri gc
seri fsck
seri config block.seconds 60    # 設定は .seri/config（INI形式）
```

## 共有（push / pull）

```
seri init --bare /Volumes/NAS/song.seri     # 共有用の保管庫（作業フォルダなし）
seri remote add origin /Volumes/NAS/song.seri
seri push                                   # 変わった部分だけを送る
seri clone /Volumes/NAS/song.seri           # 別のパソコンで
seri pull                                   # 相手の版を受け取って合流
seri clone studio:/srv/song.seri            # SSH（相手のマシンに seri が必要）
```

SSHのコマンドは環境変数 `SERI_SSH`、相手側で起動するコマンドは `SERI_REMOTE_COMMAND` で変えられます。

`seri add` には `--effort max`（重いモデルも試す）、`--block` `--carry` `--restart`（この版だけのブロック設定）を付けられます。

## 構成

| ファイル | 役割 | 仕様書 |
| --- | --- | --- |
| `objects.py` | オブジェクトの中身とID | オブジェクトとID、B.1、B.6 |
| `storage.py` | レコードと符号化（raw / flac / planes / f32int / delta / bindelta） | 保存層、B.2、B.3 |
| `engine.py` `models.py` `arx.c` | 差分の作成と復号、モデル0〜6 | B.4、B.5 |
| `formats.py` `audio.py` | 音声ファイルと中間表現、ブロック分割 | 中間表現、B.6 |
| `repo.py` | 作業フォルダ、index、ref、マージ、gc | 参照・作業フォルダ・index、マージ、gc、B.7 |
| `remote.py` | clone / fetch / pull / push、`seri serve` | リモート、B.9 |
| `cli.py` `describe.py` | コマンドと読める差分 | コマンド一覧 |

## テスト

```
python3 tests/e2e.py            # フォルダ全体の通しテスト（全版のビット一致、マージ、改ざん検出）
python3 tests/remote_test.py    # 3人で push / pull / clone（フォルダのパスと SSH）
python3 tests/long.py           # 10分の音声で6回編集（LONG_SECONDS で長さを変更）
python3 tests/make_vectors.py   # 検証用データ tests/vectors/ を作り直す
python3 tests/spec_decoder.py   # 付録Bだけから書いた復号器で検証用データを確かめる
```

`tests/spec_decoder.py` は seri パッケージのコードを使わずに付録Bの記述だけで書いた復号器です。
Rust版などの別実装は、これと同じく `tests/vectors/manifest.json` の good をすべて復号でき、bad をすべて拒否できることが条件です。
