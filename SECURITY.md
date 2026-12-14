# Security policy

## Reporting a vulnerability

Please **do not** open a public issue for security problems.
Use GitHub's private vulnerability reporting
("Security" tab → "Report a vulnerability") on this repository.

Examples of security problems:

- a crafted repository or object that makes seri crash, hang, use unbounded
  memory, or write outside the working folder
- a corrupted or tampered object that seri accepts and checks out without error
- a signature that `verify-commit` / `verify-tag` accepts but should not

This is a volunteer project. Reports are handled on a best-effort basis and
no response time is promised.

## Supported versions

Only the latest release receives fixes.
