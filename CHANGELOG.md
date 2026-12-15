# Changelog

## 1.0.0

- Record successive renders of the same track under one filename. Compare changed time ranges and restore earlier takes.
- Export a file from a revision with `seri show v1:mix.wav -o old.wav` or send its bytes to a pipe.
- Preserve WAV and AIFF bytes, including metadata. Preserve FLAC samples by default, with an option to retain the original file bytes.
- Store content by SHA-256 and choose between independent blocks and reversible audio differences. Use `add --effort max` to search for tempo changes.
- Keep separate mixes on branches. Resolve audio conflicts by auditioning the alternatives and choosing which version to keep.
- Exchange commits and tags over local folders or SSH. Sign and verify commits and annotated tags with OpenSSH.
- Check files before replacing a working set and report recordings held open by other applications on Windows.
- Validate stored objects with `fsck` and reclaim unreachable data with `gc`.

This release is experimental. Keep independent backups of important recordings.
