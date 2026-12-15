# seri Python reference implementation

This implementation accompanies the [repository format specification](../SPEC.md).
Use it to inspect the algorithms or test interoperability with the Rust CLI.
The [main README](../README.md) explains the everyday workflow.

## Run locally

Use Python 3.10 or later. Run these commands from the repository root.
Install a C compiler for the native ARX helper. Some audio tests also
require FFmpeg and libsndfile.

```sh
python -m pip install numpy scipy soundfile zstandard cryptography
python reference/bin/seri --help
python reference/tests/spec_decoder.py
```

The independent decoder checks the records in [tests/vectors](tests/vectors).
To test the Rust CLI, set `SERI_BIN` to its absolute path and run the
[interoperability tests](../tests/interop.py). See the [CI workflow](../.github/workflows/ci.yml)
for the full test environment.

## Source guide

| Files in `seri/` | Responsibility |
| --- | --- |
| `objects.py`, `storage.py` | Object IDs, record encoding and decoding |
| `audio.py`, `formats.py` | Container parsing, reconstruction and audio blocks |
| `engine.py`, `models.py`, `arx.c` | Prediction and residuals |
| `flt.py`, `tempo.py` | Floating-point samples and tempo changes |
| `repo.py`, `remote.py` | Working files, history and transfers |
| `sign.py` | SSH signatures |
| `cli.py`, `describe.py` | Commands and change summaries |
