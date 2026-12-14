# seri

**seri** is a version control tool for exported audio files.
It borrows Git's ideas (commits, branches, tags, push/pull) but stores audio
as lossless, bit-exact *differences* between versions, so keeping every mix,
bounce and stem costs far less space than keeping full copies.

> **Status: experimental.** The on-disk format is specified and tested, but
> the software is young. Keep an independent backup of anything important.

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
| `.github/workflows/ci.yml` | Linux build and test workflow |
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
Signing and verification need OpenSSH `ssh-keygen` with `-Y` support.
For the Python interoperability suite, see the dependencies and commands
in [the CI workflow](.github/workflows/ci.yml).

## License

Apache License 2.0. See [`LICENSE`](LICENSE). The software is provided
"AS IS", without warranties or conditions of any kind (section 7) and
without liability (section 8).

---

## 日本語

seri は、書き出した音声ファイルのためのバージョン管理ツールです。Git の考え方
（コミット、枝、タグ、push/pull）を使い、版どうしの差分をビット単位で
完全に戻せる形で保存します。

WAV と AIFF はファイル全体を、FLAC は標準で復号後のサンプルを復元します。
FLAC のタグなども含めて保存するには、初回の `add` の前に
`.seriattributes` に `*.flac exact-bytes` と書いてください。

**実験的なソフトウェアです。** 大事なデータは別にバックアップを取ってください。
ライセンスは Apache License 2.0 で、無保証です。
