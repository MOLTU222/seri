# seri

**seri** keeps the history of your exported audio. Keep working on `mix.wav`
under the same name. Save a version after each bounce, then bring back an
earlier take under a new name whenever you want to listen to both.

> **Status: experimental.** The on-disk format is specified and tested, but
> the software is young. Keep an independent backup of anything important.

## Compare two mixes

Run these commands in a folder containing your original `mix.wav`.
Set your name and email once per repository, or use `config --global`.

```sh
seri init
seri config user.name "Studio"
seri config user.email "studio@example.invalid"
seri add mix.wav
seri commit -m "First bounce"
seri tag v1
```

Export the edited mix over `mix.wav` in your DAW. Then run

```sh
seri diff
seri add --effort max mix.wav
seri commit -m "Adjust the fade"
seri show v1:mix.wav -o old.wav
```

Open `old.wav` beside `mix.wav`. The export leaves the current mix and index
untouched. Choose a new destination name. To keep the comparison copy out
of future commits, export outside the repository or remove it after listening.
On Windows PowerShell 5.1, use `-o` for binary output because `>` can change
the bytes. Close any files listed as in use before retrying a switch or restore.

The visible folder contains the current files. The hidden `.seri` directory
holds their history. A volume change can alter nearly every sample, making
byte-level comparisons less effective. seri can predict the new samples from
a previous take and store the prediction errors. It can also keep a complete
block when that takes less space. Savings depend on the edit.

## Features

- WAV and AIFF files are restored byte for byte. FLAC preserves the decoded
  samples by default. Use `*.flac exact-bytes` in `.seriattributes` before
  the first import to preserve the original FLAC file, including its metadata.
- Diff models for common edits: gain/fades, EQ, echo, reverb, saturation and
  distortion, varispeed and time-stretch (WSOLA)
- Git-like commands: `init`, `add`, `commit`, `log`, `branch`, `switch`,
  `merge` (choose a version), `tag`, `push`, `pull`, `clone`, `gc`, `fsck`
- SHA-256 object IDs; optional SSH signatures on commits and tags
- Remotes over a folder path or SSH

## Specification

The repository format is defined in [`SPEC.md`](SPEC.md). Any implementation
that decodes every `good` test vector and refuses every `bad` one in
`tests/vectors/` is a seri 1.0 implementation.

**Compatibility promise:** from public v1.0 on, every repository written by
any seri can be read by every later seri. See SPEC.md, "互換性の約束".

## Layout

| Path | Contents |
| --- | --- |
| `src/` | Rust implementation (the `seri` command) |
| `reference/` | Python reference implementation (slow, readable) |
| `tests/vectors/` | Conformance test vectors |
| `tests/vectors-flac/` | Additional 12-, 16- and 20-bit FLAC vectors |
| `tests/` | Rust tests, Python interoperability checks and audio benchmarks |
| `tests/ux/` | CLI checks and Git comparison scenarios |
| `.github/workflows/ci.yml` | Rust tests on Linux, macOS and Windows, Python interoperability on Linux |
| `CHANGELOG.md` | Release notes |
| `SPEC.md` | Format specification |

## Build and test

Use stable Rust with Cargo and a C compiler. Run these commands from the
repository root.

```sh
cargo build --release --locked
cargo test --locked
cargo test --locked --test vectors
```

The binary is `target/release/seri` (`seri.exe` on Windows).
The Windows x64 archive also includes a ready-to-run `seri.exe`.
Recording local time offsets uses Windows PowerShell or the system `date` command.
Signing and verification need OpenSSH `ssh-keygen` with `-Y` support.
For the Python interoperability suite, see the dependencies and commands
in [the CI workflow](.github/workflows/ci.yml).

## License

Apache License 2.0. See [`LICENSE`](LICENSE). The software is provided
"AS IS", without warranties or conditions of any kind (section 7) and
without liability (section 8).

---

## 日本語

seri は、書き出した音声ファイルのためのバージョン管理ツールです。
いつもの `mix.wav` に上書きして、気に入った段階でコミットします。
以前の版は `.seri` に残ります。最初の版に `v1` というタグを付けておけば、
`seri show v1:mix.wav -o old.wav` で、今のミックスを残したまま聴き比べられます。
出力先には新しい名前を指定してください。Windows PowerShell 5.1 では
音声のバイト列を保つため `-o` を使ってください。

WAV と AIFF はファイル全体を、FLAC は標準で復号後のサンプルを復元します。
FLAC のタグなども含めて保存するには、初回の `add` の前に
`.seriattributes` に `*.flac exact-bytes` と書いてください。

**実験的なソフトウェアです。** 大事なデータは別にバックアップを取ってください。
ライセンスは Apache License 2.0 で、無保証です。
