# Contributing

Thanks for helping improve seri.

## Ground rules

1. **The format is a promise.** Changes must not break reading of existing
   repositories. A new encoding or diff model gets a new number; existing
   numbers never change meaning (see the compatibility section of SPEC.md).
2. **Bit-exact or nothing.** Every new model must round-trip exactly and be
   defined in integer arithmetic so that all implementations agree.
3. **Spec first.** A format change needs: a SPEC.md change, new `good` and
   `bad` test vectors, and matching changes in both `src/` (Rust) and
   `reference/` (Python).
4. Shared repositories use standard encodings only. Experimental or personal
   models belong in local extensions (model ≥ 1000, encoding names `x-…`).

## Pull requests

- Run `cargo test` and the conformance tests in `tests/` before submitting.
- Sign off your commits (`git commit -s`) to certify the
  [Developer Certificate of Origin](https://developercertificate.org/).
- By contributing you agree that your contribution is licensed under the
  Apache License 2.0.

## New diff models

Proposals for models that compress common audio edits are very welcome.
Please include measurements (size as % of FLAC, encode time vs. real time)
on a few test files.
