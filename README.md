# seri

**Version control for audio.** Keep exporting to `mix.wav`. Save the takes
you care about, compare edits, and bring back an earlier mix without
overwriting the one you are working on.

```text
Before                              With seri
song/                               song/
  mix.wav                             mix.wav       current mix
  mix-final.wav                       .seri/        saved versions
  mix-final-2.wav
  mix-final-2-quieter.wav
```

You decide when to save a version with `seri add` and `seri commit`.
Your DAW keeps using the same filename. You can track project files,
stems, artwork and notes in the same repository.

> **Experimental software.** Keep an independent backup of important
> recordings. Files outside the repository, plugins and sample libraries
> need their own backups.

[Build and test](#build-and-test) · [Compare two mixes](#compare-two-mixes) · [File formats](#file-formats) · [Specification](SPEC.md)

## Compare two mixes

Run these commands in a folder containing your original `mix.wav`.
Set a display name once per repository, or use `config --global`.
Email is optional for ordinary commits. If you have set `user.email`
globally in seri, that address will be included in new commits unless
you override it in the repository. Check `seri config user.email` before
sharing your history.

```sh
seri init
seri config user.name "Studio"
seri add mix.wav
seri commit -m "First bounce"
seri tag v1
```

Export the edited mix over `mix.wav` in your DAW. Then run

```sh
seri diff
seri add mix.wav
seri commit -m "Adjust the fade"
seri show v1:mix.wav -o old.wav
```

Open `old.wav` beside `mix.wav`. The export leaves the current mix and index
untouched. Choose a new destination name. To keep the comparison copy out
of future commits, export outside the repository or remove it after listening.
On Windows PowerShell 5.1, use `-o` for binary output because `>` can change
the bytes. Close any files listed as in use before retrying a switch or restore.

## Why audio needs a different kind of diff

Turn a mix down by 3 dB and almost every sample changes. Git can store both
files, but a byte comparison alone cannot tell that the same gain change
explains most of the new waveform.

seri splits audio into blocks. It can reuse unchanged blocks and predict
edited samples from an earlier version. It saves the prediction and the
exact correction for each sample. If a complete block takes less space,
seri can store that instead.

```text
Earlier samples  ->  Apply the saved edit  ->  Predicted samples
                                             + Exact corrections
                                             -------------------
                                               Restored samples
```

The correction matters. Even if the prediction misses a sample by one bit,
the restored recording must match. The amount saved depends on the edit.
An unrelated take may need a full new recording.

For edits such as varispeed or time stretching, try `seri add --effort max mix.wav`.
It spends more time looking for a compact representation.

## File formats

Use WAV for work in progress and FLAC for delivery. **By default, seri
restores the original file bytes**, including headers and metadata.

| Input | How seri stores it |
| --- | --- |
| WAV, RF64, BW64, Wave64, AIFF, AIFF-C (including sowt), CAF | Supported linear PCM uses audio blocks. Container data is retained for exact reconstruction. |
| 32-bit and 64-bit floating-point audio | Supports reversible float32 deltas and preserves float64 bit patterns. |
| FLAC | Keeps the original file, including tags, artwork and compression settings. Small metadata edits can use binary deltas. |
| Other files and unsupported audio encodings | Stores the original bytes and can reuse matching byte ranges. |

For example, changing only the title of a 38,661-byte FLAC file added
230 bytes of stored objects in one test. That figure excludes commit and
tree data. Re-encoding an entire track can cost much more.

### Opt into sample-based FLAC history

If you prefer audio differences for 16-bit or 24-bit FLAC stems, put this
line in `.seriattributes` before adding them.

```text
stems/*.flac samples
```

This option preserves the decoded samples. It does **not** guarantee the
original tags, artwork or compressed bytes. The older `exact-bytes`
attribute selects the default behavior. After changing a rule, use
`seri add --renormalize stems/bass.flac` with the original file in place.
Changing a rule cannot recover metadata missing from an earlier version.

## Keeping local changes safe

- A new working repository includes a `.seriignore` example. Edit it to
  add rules. The untouched example stays out of the index. Git metadata
  directories and files named `.git` are excluded from new imports.
- To audition an old take, use `show -o` with a new filename. A path
  checkout only writes files present in the selected version. By default,
  `restore --source` can also remove tracked files absent from that version.
- During a merge, `merge --abort` preserves unrelated edits. If it stops
  because you edited an affected file, save a separate copy before resolving
  the conflict or retrying.

## Working with a team

- Use `seri switch -c alternate` to try a different mix on a branch.
  When edits conflict, audition the alternatives and choose which to keep.
- Share history with `clone`, `fetch`, `pull` and `push` over a folder
  path or SSH. The remote host needs seri for SSH transfers.
- Sign commits and annotated tags with SSH keys. Objects use SHA-256 IDs.
- Use `seri fsck` to check a repository. After an interruption, free up
  disk space if needed, then run `seri fsck` and `seri status`. Keep
  the recovery files inside `.seri` intact.

## Questions and feedback

Use [GitHub Issues](https://github.com/MOLTU222/seri/issues) for questions,
bug reports and feature requests. Search for a similar issue first. For a
bug report, include your operating system, the output of `seri --version`,
the commands you ran and what you expected. Remove private paths, personal
details and unpublished recordings before sharing anything.

For a possible security issue, follow the [private reporting instructions](SECURITY.md).

## Specification

The [format specification](SPEC.md) is written in Japanese. From the
public 1.0 release onward, later versions of seri will continue to read
repositories written with earlier standard formats. Local extensions are
outside this guarantee.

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
