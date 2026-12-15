# Changelog

## 1.0.0

- Record successive renders of the same track under one filename. Compare changed time ranges and restore earlier takes.
- Export a file from a revision with `seri show v1:mix.wav -o old.wav` or send its bytes to a pipe.
- Restore original file bytes by default, including FLAC tags, artwork and compression settings. Opt into sample-based FLAC history with the samples attribute.
- Track PCM in WAV, RF64, BW64, Wave64, AIFF, AIFF-C and CAF. Store changes to 32-bit floating-point audio as reversible deltas and preserve 64-bit floating-point samples.
- Reapply storage rules with `seri add --renormalize`.
- Store content by SHA-256 and choose between independent blocks and reversible audio differences. Use `add --effort max` to search for tempo changes.
- Keep separate mixes on branches. Resolve audio conflicts by auditioning the alternatives and choosing which version to keep.
- Exchange commits and tags over local folders or SSH. Sign and verify commits and annotated tags with OpenSSH.
- Check files before replacing a working set and report recordings held open by other applications on Windows.
- Protect the checked-out branch on case-insensitive volumes and recover interrupted operations when reopening a repository.
- Validate stored objects with `fsck` and reclaim unreachable data with `gc`.

This release is experimental. Keep independent backups of important recordings.
