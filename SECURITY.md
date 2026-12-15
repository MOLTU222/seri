# Security policy

## Reporting a vulnerability

Please **do not** open a public issue for security problems.
Use [GitHub private vulnerability reporting](https://github.com/MOLTU222/seri/security/advisories/new)
when available. Open **Security and quality** on the repository and select
**Report a vulnerability**. If the form is unavailable, ask the maintainer
to enable private reporting without sharing any details of the problem.
Never attach private recordings or credentials.

Examples of security problems:

- a crafted repository or object that makes seri crash, hang, use unbounded
  memory, or write outside the working folder
- a corrupted or tampered object that seri accepts and checks out without error
- a signature that `verify-commit` / `verify-tag` accepts but should not

This is a volunteer project. Reports are handled on a best-effort basis and
no response time is promised.

## Supported versions

Only the latest release receives fixes.
